//! Aggregation of transcript events into token-usage statistics.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::agent::Agent;
use crate::transcript::antigravity::AntigravityParser;
use crate::transcript::codex::CodexParser;
use crate::transcript::{Event, Usage, parse_line};

/// Rough bytes-per-token ratio for English text and code. Good enough to rank
/// tools; use the API's token-counting endpoint when exact numbers matter.
pub const BYTES_PER_TOKEN: u64 = 4;

const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const ANTIGRAVITY: &str = "antigravity";

#[derive(Debug, Default, Clone, Serialize)]
pub struct Totals {
    pub api_calls: u64,
    #[serde(flatten)]
    pub usage: Usage,
}

impl Totals {
    fn record(&mut self, usage: &Usage) {
        self.api_calls += 1;
        self.usage.add(usage);
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ToolTotals {
    pub calls: u64,
    pub bytes: u64,
    pub max_bytes: u64,
}

impl ToolTotals {
    pub fn est_tokens(&self) -> u64 {
        self.bytes / BYTES_PER_TOKEN
    }

    pub fn avg_tokens(&self) -> u64 {
        self.est_tokens().checked_div(self.calls).unwrap_or(0)
    }
}

#[derive(Debug, Default, Clone)]
pub struct Filter {
    /// Only count events at or after this ISO-8601 prefix (e.g. `2026-10-01`).
    pub since: Option<String>,
    /// Case-insensitive substring match on the project directory name.
    pub project: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Stats {
    pub totals: Totals,
    pub by_model: BTreeMap<String, Totals>,
    pub by_project: BTreeMap<String, Totals>,
    pub by_agent: BTreeMap<String, Totals>,
    pub tools: BTreeMap<String, ToolTotals>,
    pub files_scanned: u64,
    pub malformed_lines: u64,
    #[serde(skip)]
    filter: Filter,
    #[serde(skip)]
    seen_requests: HashSet<String>,
    #[serde(skip)]
    pending_tools: HashMap<String, String>,
}

impl Stats {
    pub fn new(filter: Filter) -> Self {
        Self {
            filter,
            ..Self::default()
        }
    }

    fn in_window(&self, timestamp: &str) -> bool {
        self.filter
            .since
            .as_deref()
            .is_none_or(|since| timestamp >= since)
    }

    /// Ingest one Claude Code transcript line.
    pub fn ingest_line(&mut self, project: &str, line: &str) {
        match parse_line(line) {
            Some(events) => self.apply(CLAUDE, project, events),
            None => self.malformed_lines += 1,
        }
    }

    fn apply(&mut self, agent: &str, project: &str, events: Vec<Event>) {
        for event in events {
            match event {
                Event::ApiCall {
                    request_id,
                    model,
                    timestamp,
                    usage,
                } => {
                    if !self.in_window(&timestamp) || !self.seen_requests.insert(request_id) {
                        continue;
                    }
                    self.totals.record(&usage);
                    self.by_agent
                        .entry(agent.to_string())
                        .or_default()
                        .record(&usage);
                    self.by_model.entry(model).or_default().record(&usage);
                    self.by_project
                        .entry(project.to_string())
                        .or_default()
                        .record(&usage);
                }
                Event::ToolUse { id, label } => {
                    self.pending_tools.insert(id, label);
                }
                Event::ToolResult {
                    id,
                    bytes,
                    timestamp,
                } => {
                    let label = self
                        .pending_tools
                        .remove(&id)
                        .unwrap_or_else(|| "(unknown)".to_string());
                    if !self.in_window(&timestamp) {
                        continue;
                    }
                    let bytes = bytes as u64;
                    let tool = self.tools.entry(label).or_default();
                    tool.calls += 1;
                    tool.bytes += bytes;
                    tool.max_bytes = tool.max_bytes.max(bytes);
                }
            }
        }
    }

    /// Ingest a whole Claude Code transcript. Invalid UTF-8 is replaced rather than fatal.
    pub fn ingest_reader(&mut self, project: &str, reader: impl BufRead) -> io::Result<()> {
        self.files_scanned += 1;
        for_each_line(reader, |line| self.ingest_line(project, line))
    }

    /// Ingest a whole Codex rollout. `session` is the rollout's file name; the
    /// project comes from the session's working directory.
    pub fn ingest_codex_reader(&mut self, session: &str, reader: impl BufRead) -> io::Result<()> {
        self.files_scanned += 1;
        let mut parser = CodexParser::new(session);
        for_each_line(reader, |line| match parser.parse_line(line) {
            Some(events) if events.is_empty() => {}
            Some(events) => {
                let project = parser.project().unwrap_or("(unknown)");
                if self.project_matches(project) {
                    self.apply(CODEX, project, events);
                }
            }
            None => self.malformed_lines += 1,
        })
    }

    /// Ingest a whole Antigravity transcript. `session` is the conversation
    /// id; `project` comes from the workspace it was started in.
    pub fn ingest_antigravity_reader(
        &mut self,
        session: &str,
        project: &str,
        reader: impl BufRead,
    ) -> io::Result<()> {
        self.files_scanned += 1;
        if !self.project_matches(project) {
            return Ok(());
        }
        let mut parser = AntigravityParser::new(session);
        for_each_line(reader, |line| match parser.parse_line(line) {
            Some(events) if events.is_empty() => {}
            Some(events) => self.apply(ANTIGRAVITY, project, events),
            None => self.malformed_lines += 1,
        })
    }

    fn project_matches(&self, project: &str) -> bool {
        self.filter
            .project
            .as_deref()
            .is_none_or(|needle| project.to_lowercase().contains(&needle.to_lowercase()))
    }

    /// Tools sorted by estimated tokens, largest first.
    pub fn tools_by_size(&self) -> Vec<(&str, &ToolTotals)> {
        let mut tools: Vec<_> = self.tools.iter().map(|(k, v)| (k.as_str(), v)).collect();
        tools.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then(a.0.cmp(b.0)));
        tools
    }
}

/// Scan every `*.jsonl` under `root/<project>/` (recursively, so subagent
/// transcripts are included).
pub fn scan(root: &Path, filter: Filter) -> io::Result<Stats> {
    scan_agents(&[(Agent::Claude, root.to_path_buf())], filter)
}

/// Scan the transcript roots of several agents into one [`Stats`].
///
/// Claude Code roots hold one directory per project; Codex roots hold
/// `YYYY/MM/DD/rollout-*.jsonl` files whose project comes from their content.
/// Antigravity roots hold one `<conversation>/.system_generated/logs/transcript_full.jsonl`
/// each; projects come from the sibling `history.jsonl`.
/// Cursor keeps no readable token data, so it is rejected.
pub fn scan_agents(roots: &[(Agent, PathBuf)], filter: Filter) -> io::Result<Stats> {
    if roots.iter().any(|(agent, _)| *agent == Agent::Cursor) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Cursor keeps no readable token data locally, so stats are not supported yet",
        ));
    }
    let mut stats = Stats::new(filter);
    for (agent, root) in roots {
        match agent {
            Agent::Claude => scan_claude(&mut stats, root)?,
            Agent::Codex => scan_codex(&mut stats, root)?,
            Agent::Antigravity => scan_antigravity(&mut stats, root)?,
            Agent::Cursor => unreachable!("rejected above"),
        }
    }
    Ok(stats)
}

fn scan_claude(stats: &mut Stats, root: &Path) -> io::Result<()> {
    let needle = stats.filter.project.as_deref().map(str::to_lowercase);
    let mut projects: Vec<_> = fs::read_dir(root)?
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .collect();
    projects.sort_by_key(fs::DirEntry::file_name);

    for project in projects {
        let name = project.file_name().to_string_lossy().into_owned();
        if let Some(needle) = &needle {
            if !name.to_lowercase().contains(needle) {
                continue;
            }
        }
        let mut files = Vec::new();
        collect_jsonl(&project.path(), &mut files)?;
        files.sort();
        for file in files {
            stats.ingest_reader(&name, BufReader::new(File::open(&file)?))?;
        }
    }
    Ok(())
}

fn scan_codex(stats: &mut Stats, root: &Path) -> io::Result<()> {
    let mut files = Vec::new();
    collect_jsonl(root, &mut files)?;
    files.sort();
    for file in files {
        let session = file
            .file_stem()
            .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
        stats.ingest_codex_reader(&session, BufReader::new(File::open(&file)?))?;
    }
    Ok(())
}

/// Conversation id -> workspace directory name, from `history.jsonl` next to
/// the transcript root. Transcripts don't record where they ran.
fn antigravity_projects(root: &Path) -> HashMap<String, String> {
    let Some(file) = root
        .parent()
        .and_then(|dir| File::open(dir.join("history.jsonl")).ok())
    else {
        return HashMap::new();
    };
    let mut projects = HashMap::new();
    let _ = for_each_line(BufReader::new(file), |line| {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let name = entry["workspace"]
            .as_str()
            .and_then(|w| Path::new(w).file_name())
            .map(|n| n.to_string_lossy().into_owned());
        if let (Some(id), Some(name)) = (entry["conversationId"].as_str(), name) {
            projects.entry(id.to_string()).or_insert(name);
        }
    });
    projects
}

fn scan_antigravity(stats: &mut Stats, root: &Path) -> io::Result<()> {
    let projects = antigravity_projects(root);
    let mut conversations: Vec<_> = fs::read_dir(root)?
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .collect();
    conversations.sort_by_key(fs::DirEntry::file_name);
    for dir in conversations {
        let transcript = dir
            .path()
            .join(".system_generated/logs/transcript_full.jsonl");
        let Ok(file) = File::open(&transcript) else {
            continue; // not every conversation has a full transcript
        };
        let session = dir.file_name().to_string_lossy().into_owned();
        let project = projects.get(&session).map_or("(unknown)", String::as_str);
        stats.ingest_antigravity_reader(&session, project, BufReader::new(file))?;
    }
    Ok(())
}

/// Feed each non-blank line to `f`. Invalid UTF-8 is replaced rather than fatal.
fn for_each_line(mut reader: impl BufRead, mut f: impl FnMut(&str)) -> io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if !line.is_empty() {
            f(line);
        }
    }
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // `file_type` doesn't follow symlinks, so a symlink cycle can't recurse forever.
        if entry.file_type()?.is_dir() {
            collect_jsonl(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn api_line(request_id: &str, ts: &str, input: u64) -> String {
        json!({"type": "assistant", "requestId": request_id, "timestamp": ts,
               "message": {"model": "m", "usage": {"input_tokens": input, "output_tokens": 1},
                           "content": []}})
        .to_string()
    }

    #[test]
    fn deduplicates_repeated_request_lines() {
        let mut stats = Stats::default();
        for _ in 0..3 {
            stats.ingest_line("p", &api_line("req_1", "2026-10-01", 10));
        }
        stats.ingest_line("p", &api_line("req_2", "2026-10-01", 5));
        assert_eq!(stats.totals.api_calls, 2);
        assert_eq!(stats.totals.usage.input_tokens, 15);
        assert_eq!(stats.by_project["p"].api_calls, 2);
        assert_eq!(stats.by_model["m"].usage.output_tokens, 2);
    }

    #[test]
    fn since_filter_excludes_older_events() {
        let mut stats = Stats::new(Filter {
            since: Some("2026-10-02".into()),
            ..Filter::default()
        });
        stats.ingest_line("p", &api_line("old", "2026-10-01T23:59:59Z", 10));
        stats.ingest_line("p", &api_line("new", "2026-10-02T00:00:01Z", 7));
        assert_eq!(stats.totals.usage.input_tokens, 7);
    }

    #[test]
    fn attributes_tool_results_to_their_tool() {
        let mut stats = Stats::default();
        stats.ingest_line(
            "p",
            &json!({"type": "assistant", "requestId": "r",
                    "message": {"model": "m", "usage": {}, "content": [
                        {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}},
                        {"type": "tool_use", "id": "t2", "name": "Read", "input": {}}]}})
            .to_string(),
        );
        for (id, len) in [("t1", 4000), ("t2", 400), ("orphan", 8)] {
            stats.ingest_line(
                "p",
                &json!({"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": id, "content": "x".repeat(len)}]}})
                .to_string(),
            );
        }
        let ranked: Vec<_> = stats.tools_by_size().iter().map(|(k, _)| *k).collect();
        assert_eq!(ranked, ["Bash: cargo test", "Read", "(unknown)"]);
        assert_eq!(stats.tools["Bash: cargo test"].est_tokens(), 1000);
    }

    #[test]
    fn counts_malformed_lines() {
        let mut stats = Stats::default();
        stats.ingest_line("p", "garbage");
        assert_eq!(stats.malformed_lines, 1);
    }

    #[test]
    fn ingest_reader_survives_invalid_utf8_and_blank_lines() {
        let mut data = api_line("r1", "t", 1).into_bytes();
        data.extend_from_slice(b"\n\n\xff\xfe\n");
        data.extend_from_slice(api_line("r2", "t", 2).as_bytes());
        let mut stats = Stats::default();
        stats.ingest_reader("p", &data[..]).unwrap();
        assert_eq!(stats.totals.api_calls, 2);
        assert_eq!(stats.malformed_lines, 1);
    }

    #[test]
    #[cfg(unix)]
    fn scan_survives_symlink_cycles() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("p");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("s.jsonl"), api_line("r", "t", 1) + "\n").unwrap();
        std::os::unix::fs::symlink(&project, project.join("loop")).unwrap();
        let stats = scan(root.path(), Filter::default()).unwrap();
        assert_eq!(stats.totals.api_calls, 1);
        assert_eq!(stats.files_scanned, 1);
    }
}
