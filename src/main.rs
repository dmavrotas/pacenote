use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use pacenote::agent::Agent;
use pacenote::hook;
use pacenote::install::{self, Change};
use pacenote::lint::{Severity, lint};
use pacenote::report;
use pacenote::rewrite::{self, BackendChoice, Rewriter};
use pacenote::stats::{self, Filter};

#[derive(Parser)]
#[command(
    name = "pacenote",
    version,
    about = "A co-driver for Claude Code: spend fewer tokens, waste fewer turns"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Summarize token usage from Claude Code transcripts
    Stats {
        /// Which agent's transcripts to read
        #[arg(long, value_enum, default_value_t = StatsAgent::Claude)]
        agent: StatsAgent,
        /// Transcript root (default: ~/.claude/projects, ~/.codex/sessions,
        /// ~/.gemini/antigravity-cli/brain; honours $CLAUDE_CONFIG_DIR and
        /// $CODEX_HOME). Needs a single --agent.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Only include projects whose directory name contains this text
        #[arg(long, short)]
        project: Option<String>,
        /// Only include activity on or after this date (YYYY-MM-DD)
        #[arg(long, value_name = "DATE")]
        since: Option<String>,
        /// Rows to show per table
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Emit JSON instead of a report
        #[arg(long)]
        json: bool,
    },
    /// Lint a prompt given as an argument or on stdin
    Lint {
        text: Option<String>,
        /// Include informational findings
        #[arg(long)]
        strict: bool,
    },
    /// Rewrite a prompt to be specific and token-efficient: locally by
    /// default (exit code 3 when there is nothing to add), or with your own
    /// Claude access via --mode llm
    Rewrite {
        /// The prompt (default: stdin)
        text: Option<String>,
        #[command(flatten)]
        options: RewriteArgs,
        /// Repository to describe to the rewriter
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Claude Code hook handlers (configured in settings.json)
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
}

#[derive(Subcommand)]
enum HookEvent {
    /// UserPromptSubmit: warn about vague or oversized prompts (adds no tokens)
    Prompt {
        /// Which agent is calling. Codex speaks Claude Code's protocol;
        /// Cursor can only allow or hold, so it always holds flagged prompts;
        /// Antigravity only warns (--rewrite is ignored)
        #[arg(long, value_enum, default_value_t = Agent::Claude)]
        agent: Agent,
        /// Include informational findings
        #[arg(long)]
        strict: bool,
        /// Hold flagged prompts and suggest a rewrite (uses your Claude access)
        #[arg(long)]
        rewrite: bool,
        #[command(flatten)]
        options: RewriteArgs,
    },
    /// Register the prompt hook in Claude Code's settings.json
    Install {
        #[command(flatten)]
        target: SettingsTarget,
        /// Have the hook include informational findings
        #[arg(long)]
        strict: bool,
        /// Have the hook hold flagged prompts and suggest a rewrite
        #[arg(long)]
        rewrite: bool,
        #[command(flatten)]
        options: RewriteArgs,
        /// Hook command to register (default: this binary's absolute path)
        #[arg(long)]
        command: Option<String>,
    },
    /// Remove the prompt hook from Claude Code's settings.json
    Uninstall {
        #[command(flatten)]
        target: SettingsTarget,
    },
}

#[derive(clap::Args, Clone)]
struct RewriteArgs {
    /// local: trim pastes and name the likely file (free, nothing leaves your
    /// machine). llm: rewrite with Claude using your own access.
    #[arg(long, value_enum, default_value_t = Mode::Local)]
    mode: Mode,
    /// Model for --mode llm (default: $PACENOTE_MODEL or claude-haiku-5-5)
    #[arg(long)]
    model: Option<String>,
    /// Where rewrites run
    #[arg(long, value_enum, default_value_t = BackendChoice::Auto)]
    backend: BackendChoice,
    /// Don't send the repository's file list and git status
    #[arg(long)]
    no_context: bool,
    /// Give up on a rewrite after this many seconds
    #[arg(long, default_value_t = 25)]
    timeout: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum StatsAgent {
    Claude,
    Codex,
    /// Not supported yet: Cursor keeps no readable token data locally
    Cursor,
    /// Antigravity CLI (`agy`)
    #[value(alias = "agy")]
    Antigravity,
    /// Claude Code, Codex and Antigravity together
    All,
}

impl StatsAgent {
    fn agents(self) -> Vec<Agent> {
        match self {
            StatsAgent::Claude => vec![Agent::Claude],
            StatsAgent::Codex => vec![Agent::Codex],
            StatsAgent::Cursor => vec![Agent::Cursor],
            StatsAgent::Antigravity => vec![Agent::Antigravity],
            StatsAgent::All => vec![Agent::Claude, Agent::Codex, Agent::Antigravity],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    Local,
    Llm,
}

/// A rewrite plus a one-line description of how it was made.
struct Rewritten {
    text: String,
    changed: bool,
    how: String,
}

impl RewriteArgs {
    fn rewrite(&self, prompt: &str, dir: &Path) -> Result<Rewritten> {
        match self.mode {
            Mode::Local => {
                let r = pacenote::ground::rewrite_local(prompt, dir);
                let mut how = vec!["local".to_string()];
                if let Some(target) = &r.target {
                    how.push(format!("target {target}"));
                }
                if r.trimmed_bytes > 0 {
                    how.push(format!("trimmed {} bytes of paste", r.trimmed_bytes));
                }
                if !r.changed {
                    how.push("nothing to add; prompt unchanged".to_string());
                }
                Ok(Rewritten {
                    changed: r.changed,
                    text: r.text,
                    how: how.join(" · "),
                })
            }
            Mode::Llm => {
                let rewriter = self.rewriter()?;
                let r = rewriter.rewrite(prompt, &self.context(dir))?;
                let cost = r.cost_usd.map_or(String::new(), |c| format!(" · ${c:.4}"));
                Ok(Rewritten {
                    changed: r.text.trim() != prompt.trim(),
                    how: format!(
                        "llm via {} · {} · {} in / {} out tokens{cost}",
                        r.backend, rewriter.model, r.input_tokens, r.output_tokens
                    ),
                    text: r.text,
                })
            }
        }
    }

    fn rewriter(&self) -> Result<Rewriter> {
        Rewriter::new(
            self.backend,
            self.model.clone(),
            std::time::Duration::from_secs(self.timeout),
        )
    }

    fn context(&self, dir: &Path) -> String {
        if self.no_context {
            String::new()
        } else {
            rewrite::repo_context(dir)
        }
    }

    /// Flags to forward when registering the hook.
    fn hook_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.mode == Mode::Llm {
            args.extend(["--mode".to_string(), "llm".to_string()]);
        }
        if let Some(model) = &self.model {
            args.extend(["--model".to_string(), model.clone()]);
        }
        if let Some(name) = self
            .backend
            .to_possible_value()
            .filter(|_| self.backend != BackendChoice::Auto)
        {
            args.extend(["--backend".to_string(), name.get_name().to_string()]);
        }
        if self.no_context {
            args.push("--no-context".to_string());
        }
        if self.timeout != 25 {
            args.extend(["--timeout".to_string(), self.timeout.to_string()]);
        }
        args
    }
}

#[derive(clap::Args)]
struct SettingsTarget {
    /// Which agent's hook configuration to edit
    #[arg(long, value_enum, default_value_t = Agent::Claude)]
    agent: Agent,
    /// Which settings file to edit
    #[arg(long, value_enum, default_value_t = Scope::User)]
    scope: Scope,
    /// Edit this settings file instead of the one chosen by --scope
    #[arg(long, value_name = "PATH", conflicts_with = "scope")]
    settings: Option<PathBuf>,
    /// Print the resulting settings without writing them
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Scope {
    /// ~/.claude/settings.json, ~/.codex/hooks.json, ~/.cursor/hooks.json or
    /// ~/.gemini/config/hooks.json (all projects)
    User,
    /// .claude/settings.json, .codex/hooks.json, .cursor/hooks.json or
    /// .agents/hooks.json in the current directory (shared with the team)
    Project,
    /// .claude/settings.local.json in the current directory (just you; Claude Code only)
    Local,
}

impl SettingsTarget {
    fn path(&self) -> Result<PathBuf> {
        if let Some(path) = &self.settings {
            return Ok(path.clone());
        }
        let (project_file, user_file) = match self.agent {
            Agent::Claude => (".claude/settings.json", "settings.json"),
            Agent::Codex => (".codex/hooks.json", "hooks.json"),
            Agent::Cursor => (".cursor/hooks.json", "hooks.json"),
            Agent::Antigravity => (".agents/hooks.json", "config/hooks.json"),
        };
        Ok(match self.scope {
            Scope::User => self.agent.config_dir()?.join(user_file),
            Scope::Project => PathBuf::from(project_file),
            Scope::Local if self.agent == Agent::Claude => {
                PathBuf::from(".claude/settings.local.json")
            }
            Scope::Local => anyhow::bail!("--scope local only exists for Claude Code"),
        })
    }
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Stats {
            agent,
            root,
            project,
            since,
            top,
            json,
        } => {
            let agents = agent.agents();
            anyhow::ensure!(
                root.is_none() || agents.len() == 1,
                "--root needs a single --agent, not `all`"
            );
            let roots = agents
                .into_iter()
                .map(|agent| {
                    let root = match &root {
                        Some(root) => root.clone(),
                        None => agent.transcript_root()?,
                    };
                    Ok((agent, root))
                })
                .collect::<Result<Vec<_>>>()?;
            // `all` means "whatever is installed": skip agents with no transcripts.
            let roots = if agent == StatsAgent::All {
                let found: Vec<_> = roots.iter().filter(|(_, r)| r.is_dir()).cloned().collect();
                anyhow::ensure!(!found.is_empty(), "no agent transcripts found");
                found
            } else {
                roots
            };
            let stats =
                stats::scan_agents(&roots, Filter { since, project }).with_context(|| {
                    let dirs: Vec<_> = roots.iter().map(|(_, r)| r.display().to_string()).collect();
                    format!("reading transcripts under {}", dirs.join(", "))
                })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                let home = std::env::var("HOME").ok();
                print!("{}", report::render(&stats, home.as_deref(), top));
            }
        }
        Command::Lint { text, strict } => {
            let text = match text {
                Some(t) => t,
                None => read_stdin()?,
            };
            let findings: Vec<_> = lint(&text)
                .into_iter()
                .filter(|f| strict || f.severity >= Severity::Warn)
                .collect();
            if findings.is_empty() {
                println!("No findings.");
            } else {
                println!("{}", hook::format_findings(&findings));
            }
        }
        Command::Rewrite { text, options, dir } => {
            let text = match text {
                Some(t) => t,
                None => read_stdin()?,
            };
            let result = options.rewrite(&text, &dir)?;
            println!("{}", result.text);
            eprintln!("({})", result.how);
            if !result.changed {
                std::process::exit(3);
            }
        }
        Command::Hook {
            event:
                HookEvent::Prompt {
                    agent,
                    strict,
                    rewrite,
                    options,
                },
        } => {
            // A hook must never break the user's session: swallow all errors.
            // Prompts sent by pacenote's own rewriter are ignored.
            let mut payload = String::new();
            if std::env::var_os(rewrite::REWRITING_ENV).is_none()
                && io::stdin().read_to_string(&mut payload).is_ok()
            {
                let min = if strict {
                    Severity::Info
                } else {
                    Severity::Warn
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                // Holding needs somewhere private to remember held prompts.
                let state = hook::state_dir();
                let out = if agent == Agent::Antigravity {
                    hook::antigravity_pre_invocation(&payload, min)
                } else if agent == Agent::Cursor {
                    Some(match &state {
                        Some(state) => hook::cursor_before_submit(
                            &payload,
                            |prompt, cwd| Ok(options.rewrite(prompt, cwd)?.text),
                            state,
                            now,
                        ),
                        None => r#"{"continue":true}"#.to_string(),
                    })
                } else if let (true, Some(state)) = (rewrite, &state) {
                    hook::user_prompt_submit_with_rewrite(
                        &payload,
                        min,
                        |prompt, cwd| Ok(options.rewrite(prompt, cwd)?.text),
                        |prompt, cwd| {
                            pacenote::ground::likely_target(prompt, cwd).map(|file| {
                                pacenote::lint::detect_language(prompt)
                                    .messages
                                    .likely_location
                                    .replace("{file}", &file)
                            })
                        },
                        state,
                        now,
                    )
                } else {
                    hook::user_prompt_submit(&payload, min)
                };
                // A closed stdout must not turn into a panic inside a hook.
                if let Some(out) = out {
                    let _ = writeln!(io::stdout(), "{out}");
                }
            } else if agent == Agent::Cursor {
                let _ = writeln!(io::stdout(), r#"{{"continue":true}}"#);
            }
        }
        Command::Hook {
            event:
                HookEvent::Install {
                    target,
                    strict,
                    rewrite,
                    options,
                    command,
                },
        } => {
            let command = match command {
                Some(c) => c,
                None => {
                    let exe = std::env::current_exe().context("locating the pacenote binary")?;
                    warn_if_build_dir(&exe);
                    let mut args = Vec::new();
                    if target.agent == Agent::Antigravity {
                        anyhow::ensure!(
                            !rewrite,
                            "--rewrite is not supported for Antigravity: its hooks can only warn"
                        );
                        args.extend(["--agent".to_string(), "antigravity".to_string()]);
                        if strict {
                            args.push("--strict".to_string());
                        }
                    } else if target.agent == Agent::Cursor {
                        // Cursor can only hold or allow, so rewriting is implied.
                        args.extend(["--agent".to_string(), "cursor".to_string()]);
                        args.extend(options.hook_args());
                    } else {
                        if strict {
                            args.push("--strict".to_string());
                        }
                        if rewrite {
                            args.push("--rewrite".to_string());
                            args.extend(options.hook_args());
                        }
                    }
                    install::hook_command(&exe, &args)
                }
            };
            let path = target.path()?;
            let mut settings = install::load(&path)?;
            let change = if target.agent == Agent::Antigravity {
                install::install_antigravity(&mut settings, &command)?
            } else if target.agent == Agent::Cursor {
                install::install_cursor(&mut settings, &command)?
            } else {
                install::install(&mut settings, &command)?
            };
            let verb = match change {
                Change::Added => "Added",
                Change::Updated => "Updated",
                Change::Unchanged => {
                    println!("pacenote hook already installed in {}", path.display());
                    return Ok(());
                }
            };
            commit(
                &path,
                &settings,
                target.dry_run,
                &format!("{verb} `{command}`"),
            )?;
            if target.agent == Agent::Codex && !target.dry_run {
                println!(
                    "Codex only runs hooks you have trusted: open /hooks in Codex and approve it."
                );
            }
        }
        Command::Hook {
            event: HookEvent::Uninstall { target },
        } => {
            let path = target.path()?;
            let mut settings = install::load(&path)?;
            let removed = if target.agent == Agent::Antigravity {
                install::uninstall_antigravity(&mut settings)
            } else if target.agent == Agent::Cursor {
                install::uninstall_cursor(&mut settings)
            } else {
                install::uninstall(&mut settings)
            };
            match removed {
                0 => println!("No pacenote hook found in {}", path.display()),
                n => commit(
                    &path,
                    &settings,
                    target.dry_run,
                    &format!("Removed {n} pacenote hook(s)"),
                )?,
            }
        }
    }
    Ok(())
}

/// Write (or, for a dry run, print) the edited settings and report what happened.
fn commit(path: &Path, settings: &serde_json::Value, dry_run: bool, what: &str) -> Result<()> {
    if dry_run {
        println!("{}", serde_json::to_string_pretty(settings)?);
        eprintln!("(dry run) {what} in {}", path.display());
        return Ok(());
    }
    let backup = install::save(path, settings)?;
    println!("{what} in {}", path.display());
    if let Some(backup) = backup {
        println!("Previous settings saved to {}", backup.display());
    }
    Ok(())
}

fn warn_if_build_dir(exe: &Path) {
    let components: Vec<_> = exe.components().map(|c| c.as_os_str().to_owned()).collect();
    if components
        .windows(2)
        .any(|w| w[0] == "target" && (w[1] == "debug" || w[1] == "release"))
    {
        eprintln!(
            "warning: registering a binary inside a cargo build directory ({}).\n\
             It will break on `cargo clean`; run `cargo install --path .` for a stable path.",
            exe.display()
        );
    }
}

fn read_stdin() -> Result<String> {
    if io::stdin().is_terminal() {
        anyhow::bail!("pass the prompt as an argument or pipe it on stdin");
    }
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    Ok(text)
}
