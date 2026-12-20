//! Parsing of Antigravity CLI (`agy`) transcripts
//! (`~/.gemini/antigravity-cli/brain/<conversation>/.system_generated/logs/transcript_full.jsonl`).
//!
//! Every line is one trajectory step: `{"step_index", "source", "type", "created_at", ...}`.
//! A model response (`PLANNER_RESPONSE`) carries its token counts and any
//! `tool_calls`; each tool's output follows as a `GENERIC` step. Tool calls
//! have no ids, so results are paired with calls in order.
//!
//! The format is undocumented. Parsing is deliberately lenient: unknown
//! step types and fields are ignored, and only lines that are not JSON
//! objects are reported as malformed.

use std::collections::VecDeque;

use serde_json::Value;

use super::{Event, Usage, command_label};

/// Tool names whose arguments carry a shell command.
const SHELL_TOOLS: &[&str] = &["run_command"];

/// Incremental parser for one Antigravity transcript. Use one per file.
#[derive(Debug)]
pub struct AntigravityParser {
    session: String,
    pending: VecDeque<String>,
}

impl AntigravityParser {
    /// `session` identifies the conversation; it keeps request ids unique
    /// across transcripts.
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            pending: VecDeque::new(),
        }
    }

    /// Parse one JSONL line. `None` means the line is not a JSON object.
    pub fn parse_line(&mut self, line: &str) -> Option<Vec<Event>> {
        let step: Value = serde_json::from_str(line).ok()?;
        if !step.is_object() {
            return None;
        }
        let timestamp = step["created_at"].as_str().unwrap_or("");
        let index = step["step_index"].as_u64().unwrap_or(0);
        Some(match (step["source"].as_str(), step["type"].as_str()) {
            (Some("MODEL"), Some("PLANNER_RESPONSE")) => self.planner(&step, index, timestamp),
            (Some("MODEL"), Some("GENERIC")) => self.tool_result(&step, timestamp),
            _ => vec![],
        })
    }

    fn planner(&mut self, step: &Value, index: u64, timestamp: &str) -> Vec<Event> {
        let mut events = Vec::new();
        if step["input_tokens"].is_u64() || step["output_tokens"].is_u64() {
            let get = |key: &str| step[key].as_u64().unwrap_or(0);
            events.push(Event::ApiCall {
                request_id: format!("{}#{index}", self.session),
                model: step["model"].as_str().unwrap_or("unknown").to_string(),
                timestamp: timestamp.to_string(),
                // `input_tokens` is the uncached part; Antigravity reports no cache writes.
                usage: Usage {
                    input_tokens: get("input_tokens"),
                    cache_read_input_tokens: get("cache_read_tokens"),
                    cache_creation_input_tokens: 0,
                    output_tokens: get("output_tokens"),
                },
            });
        }
        for (n, call) in step["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(name) = call["name"].as_str() else {
                continue;
            };
            let id = format!("{}#{index}.{n}", self.session);
            self.pending.push_back(id.clone());
            events.push(Event::ToolUse {
                id,
                label: tool_label(name, &call["args"]),
            });
        }
        events
    }

    /// A `GENERIC` step is the output of the oldest unanswered tool call.
    fn tool_result(&mut self, step: &Value, timestamp: &str) -> Vec<Event> {
        match self.pending.pop_front() {
            Some(id) => vec![Event::ToolResult {
                id,
                bytes: step["content"].as_str().map_or(0, str::len),
                timestamp: timestamp.to_string(),
            }],
            None => vec![],
        }
    }
}

fn tool_label(name: &str, args: &Value) -> String {
    if SHELL_TOOLS.contains(&name) {
        let command = args["CommandLine"].as_str().unwrap_or("");
        format!("shell: {}", command_label(command))
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(parser: &mut AntigravityParser, step: Value) -> Vec<Event> {
        parser.parse_line(&step.to_string()).expect("object")
    }

    fn planner(index: u64, tool_calls: Value) -> Value {
        json!({
            "step_index": index, "source": "MODEL", "type": "PLANNER_RESPONSE",
            "created_at": "2026-12-20T09:59:11Z", "model": "gemini-helium-high",
            "input_tokens": 2381, "cache_read_tokens": 11119, "output_tokens": 272,
            "tool_calls": tool_calls,
        })
    }

    #[test]
    fn planner_response_becomes_an_api_call() {
        let mut parser = AntigravityParser::new("conv");
        let events = parse(&mut parser, planner(3, json!(null)));
        assert_eq!(
            events,
            vec![Event::ApiCall {
                request_id: "conv#3".into(),
                model: "gemini-helium-high".into(),
                timestamp: "2026-12-20T09:59:11Z".into(),
                usage: Usage {
                    input_tokens: 2381,
                    output_tokens: 272,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 11119,
                },
            }]
        );
    }

    #[test]
    fn tool_results_pair_with_calls_in_order() {
        let mut parser = AntigravityParser::new("conv");
        let calls = json!([
            {"name": "run_command", "args": {"CommandLine": "cd /x && cargo test 2>&1"}},
            {"name": "view_file", "args": {"AbsolutePath": "/x/a.rs"}},
        ]);
        let events = parse(&mut parser, planner(1, calls));
        assert!(matches!(
            &events[1],
            Event::ToolUse { id, label } if id == "conv#1.0" && label == "shell: cargo test"
        ));
        assert!(matches!(
            &events[2],
            Event::ToolUse { id, label } if id == "conv#1.1" && label == "view_file"
        ));

        let result = |content: &str| {
            json!({"step_index": 2, "source": "MODEL", "type": "GENERIC",
                   "created_at": "t", "content": content})
        };
        assert_eq!(
            parse(&mut parser, result("12345")),
            vec![Event::ToolResult {
                id: "conv#1.0".into(),
                bytes: 5,
                timestamp: "t".into()
            }]
        );
        assert!(matches!(
            parse(&mut parser, result("abc")).as_slice(),
            [Event::ToolResult { id, bytes: 3, .. }] if id == "conv#1.1"
        ));
        // Nothing left to answer: an unrelated generic step is ignored.
        assert!(parse(&mut parser, result("stray")).is_empty());
    }

    #[test]
    fn other_steps_and_missing_fields_are_ignored() {
        let mut parser = AntigravityParser::new("conv");
        let user = json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT"});
        assert!(parse(&mut parser, user).is_empty());
        let bare = json!({"source": "MODEL", "type": "PLANNER_RESPONSE"});
        assert!(parse(&mut parser, bare).is_empty());
    }

    #[test]
    fn non_objects_are_malformed() {
        let mut parser = AntigravityParser::new("conv");
        assert!(parser.parse_line("not json").is_none());
        assert!(parser.parse_line("[1]").is_none());
    }
}
