//! End-to-end tests of the `pacenote` binary.

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn pacenote() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pacenote"));
    // Never touch the real ~/.local/state from tests.
    cmd.env(
        "PACENOTE_STATE_DIR",
        std::env::temp_dir().join(format!("pacenote-test-state-{}", std::process::id())),
    );
    cmd
}

fn write_jsonl(path: &std::path::Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body: Vec<String> = lines.iter().map(Value::to_string).collect();
    fs::write(path, body.join("\n") + "\n").unwrap();
}

fn assistant(req: &str, input: u64, content: Value) -> Value {
    json!({"type": "assistant", "requestId": req, "timestamp": "2026-10-05T12:00:00Z",
           "message": {"model": "claude-opus-5-5", "content": content,
                       "usage": {"input_tokens": input, "output_tokens": 10,
                                 "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 0}}})
}

#[test]
fn stats_json_over_fixture_tree() {
    let root = tempfile::tempdir().unwrap();
    let bash = json!([{"type": "tool_use", "id": "t1", "name": "Bash",
                       "input": {"command": "cd app && cargo test 2>&1"}}]);
    write_jsonl(
        &root.path().join("-home-dev-demo/s1.jsonl"),
        &[
            json!({"type": "mode", "mode": "normal"}),
            assistant("req_a", 5, json!([{"type": "thinking"}])),
            assistant("req_a", 5, bash), // same request, second content block
            json!({"type": "user", "timestamp": "2026-10-05T12:00:01Z", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "x".repeat(800)}]}}),
        ],
    );
    // Subagent transcript nested below the session directory.
    write_jsonl(
        &root
            .path()
            .join("-home-dev-demo/s1/subagents/agent-1.jsonl"),
        &[assistant("req_b", 7, json!([]))],
    );
    write_jsonl(
        &root.path().join("-home-dev-other/s2.jsonl"),
        &[assistant("req_c", 100, json!([]))],
    );

    let out = pacenote()
        .args(["stats", "--json", "--project", "demo", "--root"])
        .arg(root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();

    assert_eq!(v["files_scanned"], 2);
    assert_eq!(v["totals"]["api_calls"], 2);
    assert_eq!(v["totals"]["input_tokens"], 12);
    assert_eq!(v["tools"]["Bash: cargo test"]["bytes"], 800);
    assert!(v["by_project"].get("-home-dev-other").is_none());
}

#[test]
fn stats_text_report_renders() {
    let root = tempfile::tempdir().unwrap();
    write_jsonl(
        &root.path().join("-p/s.jsonl"),
        &[assistant("r", 1, json!([]))],
    );
    let out = pacenote()
        .args(["stats", "--root"])
        .arg(root.path())
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("TOTALS"), "{text}");
    assert!(text.contains("claude-opus-5-5"));
}

fn codex_rollout(path: &std::path::Path) {
    let line = |ts: &str, kind: &str, payload: Value| json!({"timestamp": ts, "type": kind, "payload": payload});
    let count = |ts: &str, total: u64| {
        line(
            ts,
            "event_msg",
            json!({"type": "token_count", "info": {
                "total_token_usage": {"total_tokens": total},
                "last_token_usage": {"input_tokens": 1000, "cached_input_tokens": 800,
                                     "output_tokens": 50}}}),
        )
    };
    write_jsonl(
        path,
        &[
            line(
                "2026-11-01T10:00:00Z",
                "session_meta",
                json!({"cwd": "/work/demo"}),
            ),
            line(
                "2026-11-01T10:00:00Z",
                "turn_context",
                json!({"model": "gpt-5-codex"}),
            ),
            line(
                "2026-11-01T10:01:00Z",
                "response_item",
                json!({"type": "function_call", "name": "shell", "call_id": "c1",
                       "arguments": "{\"command\":[\"bash\",\"-lc\",\"cargo test\"]}"}),
            ),
            line(
                "2026-11-01T10:01:01Z",
                "response_item",
                json!({"type": "function_call_output", "call_id": "c1", "output": "x".repeat(8000)}),
            ),
            count("2026-11-01T10:01:02Z", 1050),
            count("2026-11-01T10:01:02Z", 1050),
        ],
    );
}

#[test]
fn stats_codex_json_over_fixture_tree() {
    let root = tempfile::tempdir().unwrap();
    codex_rollout(
        &root
            .path()
            .join("2026/11/01/rollout-2026-11-01T10-00-00-abc.jsonl"),
    );
    let out = pacenote()
        .args(["stats", "--agent", "codex", "--json", "--root"])
        .arg(root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["totals"]["api_calls"], 1);
    assert_eq!(v["totals"]["input_tokens"], 200);
    assert_eq!(v["totals"]["cache_read_input_tokens"], 800);
    assert_eq!(v["by_model"]["gpt-5-codex"]["api_calls"], 1);
    assert_eq!(v["by_project"]["demo"]["api_calls"], 1);
    assert_eq!(v["by_agent"]["codex"]["api_calls"], 1);
    assert_eq!(v["tools"]["shell: cargo test"]["bytes"], 8000);
}

#[test]
fn stats_all_combines_agents_and_cursor_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    write_jsonl(
        &home.path().join("claude/projects/-p/s.jsonl"),
        &[assistant("r", 5, json!([]))],
    );
    codex_rollout(
        &home
            .path()
            .join("codex/sessions/2026/11/01/rollout-a.jsonl"),
    );
    let run = |agent: &str| {
        pacenote()
            .args(["stats", "--json", "--agent", agent])
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("CLAUDE_CONFIG_DIR", home.path().join("claude"))
            .env("CODEX_HOME", home.path().join("codex"))
            .output()
            .unwrap()
    };
    let out = run("all");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["totals"]["api_calls"], 2);
    assert_eq!(v["by_agent"]["claude"]["api_calls"], 1);
    assert_eq!(v["by_agent"]["codex"]["api_calls"], 1);

    let out = run("cursor");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Cursor"));
}

#[test]
fn stats_missing_root_fails_with_context() {
    let out = pacenote()
        .args(["stats", "--root", "/definitely/not/here"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("reading transcripts"));
}

#[test]
fn hook_prompt_round_trip() {
    let run = |payload: &str| {
        let mut child = pacenote()
            .args(["hook", "prompt"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "hooks must always exit 0");
        String::from_utf8(out.stdout).unwrap()
    };

    let vague = run(r#"{"hook_event_name":"UserPromptSubmit","prompt":"fix it"}"#);
    let v: Value = serde_json::from_str(&vague).unwrap();
    assert!(
        v["systemMessage"]
            .as_str()
            .unwrap()
            .contains("vague-target")
    );

    assert_eq!(run(r#"{"prompt":"fix the panic in src/stats.rs"}"#), "");
    assert_eq!(run("garbage"), "");
}

#[test]
fn lint_command() {
    let out = pacenote().args(["lint", "fix the bug"]).output().unwrap();
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("vague-target")
    );
}

#[test]
fn hook_install_and_uninstall_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let original = "{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"PreToolUse\": [\n      {\n        \"matcher\": \"Bash\",\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"rtk hook claude\"\n          }\n        ]\n      }\n    ]\n  }\n}\n";
    fs::write(&path, original).unwrap();

    let run = |args: &[&str]| {
        let out = pacenote()
            .args(args)
            .arg("--settings")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    assert!(run(&["hook", "install"]).starts_with("Added"));
    let installed: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let cmd = installed["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(cmd.ends_with("hook prompt"), "{cmd}");
    assert!(dir.path().join("settings.json.pacenote.bak").exists());

    assert!(run(&["hook", "install"]).contains("already installed"));
    assert!(run(&["hook", "uninstall"]).starts_with("Removed 1"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn hook_install_dry_run_does_not_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let out = pacenote()
        .args([
            "hook",
            "install",
            "--dry-run",
            "--command",
            "pacenote hook prompt",
            "--settings",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("UserPromptSubmit"));
    assert!(!path.exists());
}

#[test]
fn hook_install_refuses_invalid_json() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    fs::write(&path, "{ not json").unwrap();
    let out = pacenote()
        .args(["hook", "install", "--settings"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
}

#[test]
fn rewrite_local_names_target_or_exits_3() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/billing.rs"), "fn invoice_total() {}\n").unwrap();
    fs::write(dir.path().join("src/auth.rs"), "fn login() {}\n").unwrap();

    let out = pacenote()
        .args(["rewrite", "billing is broken, fix it", "--dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("`src/billing.rs`"));

    let out = pacenote()
        .args(["rewrite", "fix it", "--dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "nothing to add");
}

#[test]
fn hook_local_rewrite_trims_a_pasted_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut log: String = (0..2_000)
        .map(|i| format!("2026-10-30T14:00:00Z INFO request {i} ok\n"))
        .collect();
    log.push_str(
        "2026-10-30T14:01:00Z ERROR checkout failed\nValueError: total cannot be negative\n",
    );
    let payload = json!({"prompt": format!("checkout fails, logs:\n\n{log}\n\nfix it"),
                         "session_id": unique_session(), "cwd": dir.path()})
    .to_string();
    let mut child = pacenote()
        .args(["hook", "prompt", "--rewrite"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["decision"], "block");
    let reason = v["reason"].as_str().unwrap();
    assert!(
        reason.contains("large-paste") && reason.contains("ValueError: total cannot be negative")
    );
    assert!(
        reason.len() < 2_000,
        "the suggestion is the excerpt, not the log"
    );
}

/// Hold state lives in the system temp dir, so each run needs its own session.
fn unique_session() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("cli-test-{}-{nanos}", std::process::id())
}

fn run_with_stdin(
    args: &[&str],
    envs: &[(&str, &std::path::Path)],
    stdin: &str,
) -> std::process::Output {
    let mut cmd = pacenote();
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn codex_hook_install_and_uninstall_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let env = [("CODEX_HOME", home.path())];
    let cmd = |action: &str| {
        pacenote()
            .args(["hook", action, "--agent", "codex"])
            .env("CODEX_HOME", home.path())
            .output()
            .unwrap()
    };
    let out = cmd("install");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("/hooks"));
    let config: Value =
        serde_json::from_str(&fs::read_to_string(home.path().join("hooks.json")).unwrap()).unwrap();
    let command = config["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(command.ends_with("hook prompt"), "{command}");
    // The registered hook speaks Claude Code's protocol, which Codex shares.
    let out = run_with_stdin(&["hook", "prompt"], &env, r#"{"prompt":"fix it"}"#);
    assert!(String::from_utf8_lossy(&out.stdout).contains("systemMessage"));

    assert!(cmd("uninstall").status.success());
    let config: Value =
        serde_json::from_str(&fs::read_to_string(home.path().join("hooks.json")).unwrap()).unwrap();
    assert_eq!(config, json!({}));
}

#[test]
fn cursor_hook_install_and_hold_flow() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hooks.json");
    fs::write(
        &file,
        r#"{"version":1,"hooks":{"stop":[{"command":"./done.sh"}]}}"#,
    )
    .unwrap();
    let out = pacenote()
        .args(["hook", "install", "--agent", "cursor", "--settings"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let command = config["hooks"]["beforeSubmitPrompt"][0]["command"]
        .as_str()
        .unwrap();
    assert!(command.contains("hook prompt --agent cursor"), "{command}");
    assert_eq!(config["hooks"]["stop"][0]["command"], "./done.sh");

    let session = format!("it-{}", std::process::id());
    let payload =
        json!({"prompt": "fix it", "conversation_id": session, "workspace_roots": [dir.path()]});
    let run = || {
        run_with_stdin(
            &["hook", "prompt", "--agent", "cursor"],
            &[],
            &payload.to_string(),
        )
    };

    // A vague prompt with nothing to add (local rewrite) is allowed...
    let out: Value = serde_json::from_slice(&run().stdout).unwrap();
    assert_eq!(out, json!({"continue": true}));
    // ...and a pasted log is held with the trimmed version, then released.
    let log = format!(
        "start\nERROR boom\nTraceback (most recent call last):\n{}",
        "noise line\n".repeat(3000)
    );
    let payload = json!({"prompt": format!("fix it, logs: {log}"), "conversation_id": session, "workspace_roots": [dir.path()]});
    let held: Value = serde_json::from_slice(
        &run_with_stdin(
            &["hook", "prompt", "--agent", "cursor"],
            &[],
            &payload.to_string(),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(held["continue"], false, "{held}");
    assert!(
        held["user_message"]
            .as_str()
            .unwrap()
            .contains("ERROR boom")
    );
    let again: Value = serde_json::from_slice(
        &run_with_stdin(
            &["hook", "prompt", "--agent", "cursor"],
            &[],
            &payload.to_string(),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(again, json!({"continue": true}));

    assert!(
        pacenote()
            .args(["hook", "uninstall", "--agent", "cursor", "--settings"])
            .arg(&file)
            .output()
            .unwrap()
            .status
            .success()
    );
    let config: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        config,
        json!({"version": 1, "hooks": {"stop": [{"command": "./done.sh"}]}})
    );
}

#[test]
fn scope_local_is_claude_only_and_bad_cursor_input_is_allowed() {
    let out = pacenote()
        .args([
            "hook",
            "install",
            "--agent",
            "codex",
            "--scope",
            "local",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("only exists for Claude Code"));
    let out = run_with_stdin(&["hook", "prompt", "--agent", "cursor"], &[], "garbage");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        r#"{"continue":true}"#
    );
}

/// A fixture `~/.gemini/antigravity-cli` with one conversation that ran a
/// shell command, plus the `history.jsonl` that names its workspace.
fn antigravity_fixture(gemini: &std::path::Path) {
    let conversation = "c0ffee00-0000-0000-0000-000000000001";
    write_jsonl(
        &gemini
            .join("antigravity-cli/brain")
            .join(conversation)
            .join(".system_generated/logs/transcript_full.jsonl"),
        &[
            json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                   "created_at": "2026-12-01T10:00:00Z", "content": "run the tests"}),
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                   "created_at": "2026-12-01T10:00:01Z", "model": "gemini-helium-high",
                   "input_tokens": 100, "cache_read_tokens": 900, "output_tokens": 20,
                   "tool_calls": [{"name": "run_command",
                                   "args": {"CommandLine": "cd app && cargo test 2>&1"}}]}),
            json!({"step_index": 2, "source": "MODEL", "type": "GENERIC",
                   "created_at": "2026-12-01T10:00:02Z", "content": "x".repeat(4000)}),
        ],
    );
    write_jsonl(
        &gemini.join("antigravity-cli/history.jsonl"),
        &[
            json!({"display": "run the tests", "workspace": "/home/dev/demo",
                 "conversationId": conversation}),
        ],
    );
}

#[test]
fn stats_reads_antigravity_transcripts() {
    let home = tempfile::tempdir().unwrap();
    antigravity_fixture(&home.path().join(".gemini"));
    let out = pacenote()
        .args(["stats", "--json", "--agent", "agy"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["totals"]["api_calls"], 1);
    assert_eq!(v["totals"]["cache_read_input_tokens"], 900);
    assert_eq!(v["by_agent"]["antigravity"]["api_calls"], 1);
    assert_eq!(v["by_project"]["demo"]["api_calls"], 1);
    assert_eq!(v["tools"]["shell: cargo test"]["bytes"], 4000);
}

#[test]
fn stats_all_skips_agents_that_are_not_installed() {
    let home = tempfile::tempdir().unwrap();
    antigravity_fixture(&home.path().join(".gemini"));
    let run = |args: &[&str]| {
        pacenote()
            .arg("stats")
            .args(args)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("CLAUDE_CONFIG_DIR", home.path().join("claude"))
            .env("CODEX_HOME", home.path().join("codex"))
            .output()
            .unwrap()
    };
    let out = run(&["--json", "--agent", "all"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["by_agent"]["antigravity"]["api_calls"], 1);

    // With nothing installed at all, say so rather than print an empty report.
    let empty = tempfile::tempdir().unwrap();
    let out = pacenote()
        .args(["stats", "--agent", "all"])
        .env("HOME", empty.path())
        .env("USERPROFILE", empty.path())
        .env("CLAUDE_CONFIG_DIR", empty.path().join("claude"))
        .env("CODEX_HOME", empty.path().join("codex"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no agent transcripts"));
}

#[test]
fn antigravity_hook_install_warn_and_uninstall_flow() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hooks.json");
    let other =
        json!({"rtk-rewrite": {"enabled": true, "PreToolUse": [{"matcher": "run_command"}]}});
    fs::write(&file, other.to_string()).unwrap();
    let install = |extra: &[&str]| {
        pacenote()
            .args(["hook", "install", "--agent", "antigravity", "--settings"])
            .arg(&file)
            .args(extra)
            .output()
            .unwrap()
    };
    let out = install(&[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(config["rtk-rewrite"], other["rtk-rewrite"]);
    let command = config["pacenote"]["PreInvocation"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        command.contains("hook prompt --agent antigravity"),
        "{command}"
    );

    // The installed command warns on a vague first prompt, silently ignores later model calls.
    let run = |payload: Value| {
        run_with_stdin(
            &["hook", "prompt", "--agent", "antigravity"],
            &[],
            &payload.to_string(),
        )
    };
    let out = run(json!({"lastUserInput": "fix it", "invocationNum": 0}));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v["injectSteps"][0]["systemMessage"]["metadata"]["user_markdown"]
            .as_str()
            .unwrap()
            .contains("vague-target")
    );
    let out = run(json!({"lastUserInput": "fix it", "invocationNum": 3}));
    assert!(out.stdout.is_empty());

    // Hold-and-rewrite needs a way to block a prompt, which Antigravity lacks.
    let out = install(&["--rewrite"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--rewrite"));

    let out = pacenote()
        .args(["hook", "uninstall", "--agent", "antigravity", "--settings"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success());
    let config: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(config, other);
}
