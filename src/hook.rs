//! Claude Code hook handlers.
//!
//! Hooks must never get in the user's way: any malformed input results in no
//! output, and feedback goes to the user through `systemMessage`, which is
//! not added to Claude's context, so the hook costs zero tokens.
//!
//! With rewriting enabled, a prompt with a warn-level finding is *held*
//! (blocked) and a rewrite is shown instead. Resubmitting the original prompt
//! unchanged within [`HOLD_WINDOW_SECS`] sends it as-is. The hook only blocks
//! when it has a rewrite to offer; on any rewrite failure it falls back to
//! the plain warning.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;
use serde_json::json;

use crate::lint::{Finding, Severity, detect_language, lint};

/// Where held prompts are remembered: `$PACENOTE_STATE_DIR`, else
/// `$XDG_STATE_HOME/pacenote`, else `~/.local/state/pacenote`. It is created
/// private to the user (a shared temp directory would let another user plant
/// a symlink there). `None` when no safe directory is available, in which
/// case holding is skipped.
pub fn state_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("PACENOTE_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_STATE_HOME").map(|d| PathBuf::from(d).join("pacenote")))
        .or_else(|| {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
            Some(PathBuf::from(home).join(".local/state/pacenote"))
        })?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir).ok()?;
    Some(dir)
}

/// How long a held prompt can be resubmitted unchanged to send it as-is.
pub const HOLD_WINDOW_SECS: u64 = 600;

#[derive(Deserialize)]
struct PromptSubmit {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    cwd: Option<PathBuf>,
}

/// Handle a `UserPromptSubmit` payload. Returns the JSON to print on stdout,
/// or `None` when there is nothing to say.
pub fn user_prompt_submit(payload: &str, min_severity: Severity) -> Option<String> {
    let input: PromptSubmit = serde_json::from_str(payload).ok()?;
    let findings = findings(&input.prompt, min_severity);
    warning(&findings)
}

/// Rewrite-enabled variant.
///
/// - `rewrite(prompt, cwd)` produces the suggestion for a held prompt (one
///   with a warn-level finding); an unchanged result means "nothing to add".
/// - `hint(prompt, cwd)` may return a one-line note for Claude (the likely
///   file). It is attached as `additionalContext` to prompts that go through,
///   so it costs a few tokens only when it is confident.
/// - `state_dir` remembers held prompts; `now` is the current Unix time.
pub fn user_prompt_submit_with_rewrite(
    payload: &str,
    min_severity: Severity,
    rewrite: impl FnOnce(&str, &Path) -> Result<String>,
    hint: impl FnOnce(&str, &Path) -> Option<String>,
    state_dir: &Path,
    now: u64,
) -> Option<String> {
    let input: PromptSubmit = serde_json::from_str(payload).ok()?;
    let findings = findings(&input.prompt, min_severity);
    let held_codes: Vec<&str> = findings
        .iter()
        .filter(|f| f.severity == Severity::Warn)
        .map(|f| f.code)
        .collect();
    let cwd = input.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
    let mut notes = Vec::new();

    match try_hold(
        &input.prompt,
        &input.session_id,
        &cwd,
        &held_codes,
        rewrite,
        state_dir,
        now,
    ) {
        Hold::Held(reason) => {
            return Some(json!({ "decision": "block", "reason": reason }).to_string());
        }
        Hold::Resubmitted => return None, // the user chose to send it as-is
        Hold::Pass(note) => notes.extend(note),
    }

    let mut out = serde_json::Map::new();
    let mut message: Vec<String> = Vec::new();
    if !findings.is_empty() {
        message.push(format_findings(&findings));
    }
    message.extend(notes);
    if let Some(hint) = hint(&input.prompt, &cwd) {
        message.push(format!("pacenote [hint] {hint}"));
        out.insert(
            "hookSpecificOutput".into(),
            json!({ "hookEventName": "UserPromptSubmit", "additionalContext": hint }),
        );
    }
    if !message.is_empty() {
        out.insert("systemMessage".into(), json!(message.join("\n")));
    }
    (!out.is_empty()).then(|| serde_json::Value::Object(out).to_string())
}

/// What to do with a prompt that has warn-level findings.
enum Hold {
    /// Block it and show this text (the rewrite) instead.
    Held(String),
    /// The user resubmitted a held prompt unchanged: let it through silently.
    Resubmitted,
    /// Let it through, optionally with a note about why no rewrite was offered.
    Pass(Option<String>),
}

/// Hold a prompt with warn-level findings (`held_codes`) when `rewrite` has a
/// better version to offer, remembering it so an unchanged resubmission goes
/// through.
fn try_hold(
    prompt: &str,
    session_id: &str,
    cwd: &Path,
    held_codes: &[&str],
    rewrite: impl FnOnce(&str, &Path) -> Result<String>,
    state_dir: &Path,
    now: u64,
) -> Hold {
    if held_codes.is_empty() {
        return Hold::Pass(None);
    }
    let hold = HoldState::new(state_dir, session_id);
    if hold.take_if_resubmitted(prompt, now) {
        return Hold::Resubmitted;
    }
    match rewrite(prompt, cwd) {
        Ok(text) if text.trim() != prompt.trim() => {
            hold.remember(prompt, now);
            let messages = &detect_language(prompt).messages;
            Hold::Held(format!(
                "{}\n\n{}\n\n{}",
                messages.held.replace("{codes}", &held_codes.join(", ")),
                text.trim(),
                messages.hold_hint
            ))
        }
        Ok(_) => Hold::Pass(None),
        Err(e) => Hold::Pass(Some(format!("(pacenote rewrite unavailable: {e:#})"))),
    }
}

#[derive(Deserialize)]
struct CursorPrompt {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    workspace_roots: Vec<PathBuf>,
}

/// Handle Cursor's `beforeSubmitPrompt`. Cursor can only allow or block a
/// prompt (no warnings, no added context), so this holds prompts with
/// warn-level findings and shows the rewrite in `user_message`; everything
/// else, including any malformed input, is allowed. Always returns the JSON
/// to print.
pub fn cursor_before_submit(
    payload: &str,
    rewrite: impl FnOnce(&str, &Path) -> Result<String>,
    state_dir: &Path,
    now: u64,
) -> String {
    const ALLOW: &str = r#"{"continue":true}"#;
    let Ok(input) = serde_json::from_str::<CursorPrompt>(payload) else {
        return ALLOW.into();
    };
    let findings = findings(&input.prompt, Severity::Warn);
    let codes: Vec<&str> = findings.iter().map(|f| f.code).collect();
    let cwd = input
        .workspace_roots
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("."));
    match try_hold(
        &input.prompt,
        &input.conversation_id,
        &cwd,
        &codes,
        rewrite,
        state_dir,
        now,
    ) {
        Hold::Held(reason) => json!({ "continue": false, "user_message": reason }).to_string(),
        Hold::Resubmitted | Hold::Pass(_) => ALLOW.into(),
    }
}

#[derive(Deserialize)]
struct AntigravityInvocation {
    #[serde(default, rename = "lastUserInput")]
    last_user_input: String,
    /// Index of the model call within the turn; 0 is the first one.
    #[serde(default, rename = "invocationNum")]
    invocation_num: u64,
}

/// Handle Antigravity's `PreInvocation` hook, which fires before *every*
/// model call, so only the first call of a turn (the user's prompt) is
/// linted. The warning is shown to the user as `user_markdown`; the model
/// receives an empty system message, so the hook costs zero tokens.
pub fn antigravity_pre_invocation(payload: &str, min_severity: Severity) -> Option<String> {
    let input: AntigravityInvocation = serde_json::from_str(payload).ok()?;
    if input.invocation_num != 0 {
        return None;
    }
    let findings = findings(&input.last_user_input, min_severity);
    (!findings.is_empty()).then(|| {
        json!({ "injectSteps": [{ "systemMessage": {
            "systemMessage": "",
            "metadata": { "user_markdown": format_findings(&findings) },
        } }] })
        .to_string()
    })
}

fn findings(prompt: &str, min_severity: Severity) -> Vec<Finding> {
    lint(prompt)
        .into_iter()
        .filter(|f| f.severity >= min_severity)
        .collect()
}

fn warning(findings: &[Finding]) -> Option<String> {
    (!findings.is_empty())
        .then(|| json!({ "systemMessage": format_findings(findings) }).to_string())
}

pub fn format_findings(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|f| format!("pacenote [{}] {}", f.code, f.message))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The last held prompt of a session, stored as `<hash> <unix time>`.
struct HoldState {
    path: PathBuf,
}

impl HoldState {
    fn new(dir: &Path, session_id: &str) -> Self {
        Self {
            path: dir.join(format!("pacenote-held-{:016x}", hash(session_id))),
        }
    }

    fn remember(&self, prompt: &str, now: u64) {
        let _ = fs::write(&self.path, format!("{:016x} {now}", hash(prompt.trim())));
    }

    /// Was this exact prompt held recently? Clears the record either way.
    fn take_if_resubmitted(&self, prompt: &str, now: u64) -> bool {
        let Ok(record) = fs::read_to_string(&self.path) else {
            return false;
        };
        let _ = fs::remove_file(&self.path);
        let mut parts = record.split_whitespace();
        let same = parts.next() == Some(format!("{:016x}", hash(prompt.trim())).as_str());
        let recent = parts
            .next()
            .and_then(|t| t.parse::<u64>().ok())
            .is_some_and(|held_at| now.saturating_sub(held_at) <= HOLD_WINDOW_SECS);
        same && recent
    }
}

/// FNV-1a. Unlike `DefaultHasher`, its output is specified, so a hold
/// recorded by one pacenote build is understood by the next.
fn hash(value: &str) -> u64 {
    value.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::path::Path;

    #[test]
    fn emits_system_message_for_vague_prompt() {
        let out = user_prompt_submit(r#"{"prompt":"fix it","session_id":"s"}"#, Severity::Warn)
            .expect("finding");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(
            v["systemMessage"]
                .as_str()
                .unwrap()
                .contains("vague-target")
        );
        assert!(
            v.get("hookSpecificOutput").is_none(),
            "must not add context tokens"
        );
    }

    #[test]
    fn silent_for_good_prompt_or_bad_payload() {
        let good = r#"{"prompt":"fix the panic in src/stats.rs so `cargo test` passes"}"#;
        assert_eq!(user_prompt_submit(good, Severity::Info), None);
        assert_eq!(user_prompt_submit("not json", Severity::Info), None);
    }

    #[test]
    fn antigravity_warns_the_user_without_telling_the_model() {
        let payload = r#"{"lastUserInput":"fix it","invocationNum":0}"#;
        let out = antigravity_pre_invocation(payload, Severity::Warn).expect("finding");
        let v: Value = serde_json::from_str(&out).unwrap();
        let message = &v["injectSteps"][0]["systemMessage"];
        assert_eq!(message["systemMessage"], "", "the model must see nothing");
        assert!(
            message["metadata"]["user_markdown"]
                .as_str()
                .unwrap()
                .contains("vague-target")
        );
    }

    #[test]
    fn antigravity_lints_only_the_first_model_call_of_a_turn() {
        let follow_up = r#"{"lastUserInput":"fix it","invocationNum":2}"#;
        assert_eq!(antigravity_pre_invocation(follow_up, Severity::Warn), None);
        let good = r#"{"lastUserInput":"fix the panic in src/stats.rs so `cargo test` passes"}"#;
        assert_eq!(antigravity_pre_invocation(good, Severity::Info), None);
        assert_eq!(antigravity_pre_invocation("not json", Severity::Info), None);
    }

    fn held(payload: &str, dir: &Path, now: u64, rewrite: &str) -> Option<Value> {
        let rewrite = rewrite.to_string();
        user_prompt_submit_with_rewrite(
            payload,
            Severity::Warn,
            |_, _| Ok(rewrite),
            |_, _| None,
            dir,
            now,
        )
        .map(|out| serde_json::from_str(&out).unwrap())
    }

    #[test]
    fn rewrite_holds_flagged_prompt_then_releases_unchanged_resubmit() {
        let dir = tempfile::tempdir().unwrap();
        let payload = r#"{"prompt":"fix the bug","session_id":"s1","cwd":"/repo"}"#;

        let first = held(payload, dir.path(), 1_000, "Fix the crash in src/cart.rs").unwrap();
        assert_eq!(first["decision"], "block");
        let reason = first["reason"].as_str().unwrap();
        assert!(reason.contains("vague-target") && reason.contains("Fix the crash in src/cart.rs"));

        // Same prompt again within the window: sent as-is.
        assert_eq!(held(payload, dir.path(), 1_100, "unused"), None);
        // The hold was consumed: a third identical prompt is held again.
        assert_eq!(
            held(payload, dir.path(), 1_200, "again").unwrap()["decision"],
            "block"
        );
    }

    #[test]
    fn hold_expires_and_is_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let s1 = r#"{"prompt":"fix it","session_id":"s1"}"#;
        let s2 = r#"{"prompt":"fix it","session_id":"s2"}"#;
        held(s1, dir.path(), 0, "Fix X").unwrap();
        assert!(
            held(s2, dir.path(), 10, "Fix X").is_some(),
            "other session is unaffected"
        );
        assert!(
            held(s1, dir.path(), HOLD_WINDOW_SECS + 1, "Fix X").is_some(),
            "expired hold"
        );
    }

    #[test]
    fn rewrite_failure_or_no_change_never_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let payload = r#"{"prompt":"fix it","session_id":"s"}"#;
        let failed = user_prompt_submit_with_rewrite(
            payload,
            Severity::Warn,
            |_, _| anyhow::bail!("offline"),
            |_, _| None,
            dir.path(),
            0,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&failed).unwrap();
        assert!(v.get("decision").is_none());
        assert!(
            v["systemMessage"]
                .as_str()
                .unwrap()
                .contains("rewrite unavailable: offline")
        );

        let unchanged = held(payload, dir.path(), 0, "fix it").unwrap();
        assert!(unchanged.get("decision").is_none());
    }

    #[test]
    fn clean_prompts_skip_the_rewriter() {
        let dir = tempfile::tempdir().unwrap();
        let out = user_prompt_submit_with_rewrite(
            r#"{"prompt":"fix the panic in src/stats.rs","session_id":"s"}"#,
            Severity::Warn,
            |_, _| panic!("rewriter must not be called"),
            |_, _| None,
            dir.path(),
            0,
        );
        assert_eq!(out, None);
    }

    #[test]
    fn confident_hint_goes_to_claude_as_context_without_holding() {
        let dir = tempfile::tempdir().unwrap();
        let out = user_prompt_submit_with_rewrite(
            r#"{"prompt":"pagination is broken, can you fix it","session_id":"s"}"#,
            Severity::Warn,
            |_, _| panic!("not flagged: no rewrite, no hold"),
            |_, _| Some("Likely location: `shop/pagination.py`.".into()),
            dir.path(),
            0,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v.get("decision").is_none(), "never blocks for a hint");
        assert_eq!(
            v["hookSpecificOutput"]["additionalContext"],
            "Likely location: `shop/pagination.py`."
        );
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        assert!(v["systemMessage"].as_str().unwrap().contains("[hint]"));
    }

    #[test]
    fn no_hint_and_no_findings_means_no_output() {
        let dir = tempfile::tempdir().unwrap();
        let out = user_prompt_submit_with_rewrite(
            r#"{"prompt":"yes","session_id":"s"}"#,
            Severity::Warn,
            |_, _| panic!("unused"),
            |_, _| None,
            dir.path(),
            0,
        );
        assert_eq!(out, None);
    }

    #[test]
    fn held_message_uses_prompt_language() {
        let dir = tempfile::tempdir().unwrap();
        let v = held(
            r#"{"prompt":"διόρθωσέ το","session_id":"s"}"#,
            dir.path(),
            0,
            "Διόρθωσε το X",
        )
        .unwrap();
        assert!(v["reason"].as_str().unwrap().contains("κρατήθηκε"));
    }

    #[test]
    fn severity_threshold_filters_info() {
        let p = r#"{"prompt":"refactor the payment module into smaller pieces"}"#;
        assert_eq!(user_prompt_submit(p, Severity::Warn), None);
        assert!(user_prompt_submit(p, Severity::Info).is_some());
    }

    fn cursor(payload: &str, dir: &Path, now: u64, rewrite: &str) -> Value {
        let out = cursor_before_submit(payload, |_, _| Ok(rewrite.to_string()), dir, now);
        serde_json::from_str(&out).unwrap()
    }

    #[test]
    fn cursor_holds_vague_prompt_then_allows_unchanged_resubmit() {
        let dir = tempfile::tempdir().unwrap();
        let payload = r#"{"prompt":"fix it","conversation_id":"c1","workspace_roots":["/repo"]}"#;
        let first = cursor(payload, dir.path(), 1_000, "Fix the crash in src/cart.rs");
        assert_eq!(first["continue"], false);
        let message = first["user_message"].as_str().unwrap();
        assert!(message.contains("vague-target"));
        assert!(message.contains("Fix the crash in src/cart.rs"));
        assert_eq!(
            cursor(payload, dir.path(), 1_100, "again")["continue"],
            true
        );
    }

    #[test]
    fn cursor_allows_good_prompts_bad_payloads_and_failed_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let good = r#"{"prompt":"fix the panic in src/stats.rs so `cargo test` passes"}"#;
        assert_eq!(cursor(good, dir.path(), 0, "x"), json!({"continue": true}));
        assert_eq!(
            cursor("not json", dir.path(), 0, "x"),
            json!({"continue": true})
        );
        let vague = r#"{"prompt":"fix it","conversation_id":"c2"}"#;
        let out = cursor_before_submit(vague, |_, _| anyhow::bail!("boom"), dir.path(), 0);
        assert_eq!(out, r#"{"continue":true}"#);
        // an unchanged rewrite means there is nothing to add
        assert_eq!(cursor(vague, dir.path(), 0, "fix it")["continue"], true);
    }
}
