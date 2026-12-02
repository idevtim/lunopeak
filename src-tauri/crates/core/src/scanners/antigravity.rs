//! Google Antigravity conversations. The desktop app, the `agy` CLI and the
//! IDE each keep an app-data folder under `~/.gemini/`: `antigravity`,
//! `antigravity-cli`, `antigravity-ide`. In each:
//!
//! - `brain/<conversation id>/.system_generated/logs/transcript_full.jsonl`
//!   (and `transcript.jsonl`, plus `chunks/<name>/NNNNNNNN.jsonl`): one line
//!   per step, plain JSON. Model responses carry `model`, `input_tokens`,
//!   `cache_read_tokens` and `output_tokens`, with `created_at`.
//! - `conversation_summaries.db`: SQLite, each conversation's
//!   `workspace_uris`, which is where its folder comes from.
//!
//! Conversations from before the transcripts existed (`conversations/*.pb`,
//! encrypted) have no readable tokens and are not listed. Cost is priced with
//! `pricing::gemini_cost_of`.

use crate::models::{Session, SlotSpend, TokenUsage, SPEND_SLOT_MS};
use crate::pricing;
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// The app-data folders, newest product first.
pub const APP_DIRS: [&str; 3] = ["antigravity-cli", "antigravity", "antigravity-ide"];

pub fn roots() -> Vec<PathBuf> {
    let Some(gemini) = dirs::home_dir().map(|h| h.join(".gemini")) else {
        return Vec::new();
    };
    APP_DIRS.iter().map(|d| gemini.join(d)).filter(|p| p.is_dir()).collect()
}

/// Each conversation's logs folder, across every app-data folder.
pub fn log_dirs(roots: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for root in roots {
        let Ok(brain) = std::fs::read_dir(root.join("brain")) else { continue };
        for conv in brain.flatten() {
            let logs = conv.path().join(".system_generated").join("logs");
            if logs.is_dir() {
                out.push((conv.file_name().to_string_lossy().into_owned(), logs));
            }
        }
    }
    out
}

/// The step files of one conversation: the full transcript (or the short
/// one when there is no full one) and its chunks.
pub fn step_files(logs: &Path) -> Vec<PathBuf> {
    let name = if logs.join("transcript_full.jsonl").is_file() { "transcript_full" } else { "transcript" };
    let mut files = vec![logs.join(format!("{name}.jsonl"))];
    if let Ok(chunks) = std::fs::read_dir(logs.join("chunks").join(name)) {
        let mut c: Vec<PathBuf> = chunks.flatten().map(|e| e.path()).collect();
        c.sort();
        files.extend(c);
    }
    files.retain(|f| f.is_file());
    files
}

/// Every step once, in order, from `step_files`.
pub fn read_steps(logs: &Path) -> Vec<Value> {
    let mut by_index: BTreeMap<i64, Value> = BTreeMap::new();
    let mut unindexed = Vec::new();
    for file in step_files(logs) {
        let Ok(f) = std::fs::File::open(&file) else { continue };
        for line in BufReader::new(f).lines().map_while(std::result::Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match v.get("step_index").and_then(Value::as_i64) {
                Some(i) => {
                    by_index.insert(i, v);
                }
                None => unindexed.push(v),
            }
        }
    }
    by_index.into_values().chain(unindexed).collect()
}

/// Conversation id → its workspace folders, from every app's summaries DB.
pub fn workspaces(roots: &[PathBuf]) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for root in roots {
        let db = root.join("conversation_summaries.db");
        if !db.is_file() {
            continue;
        }
        let Ok(conn) = super::live_cursor::open_readonly(&db) else { continue };
        let Ok(mut stmt) = conn.prepare("SELECT conversation_id, workspace_uris FROM conversation_summaries") else {
            continue;
        };
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
        for (id, uris) in rows.into_iter().flatten().flatten() {
            let paths: Vec<String> = serde_json::from_str::<Vec<String>>(&uris)
                .unwrap_or_default()
                .iter()
                .filter_map(|u| file_uri_path(u))
                .collect();
            out.entry(id).or_insert(paths);
        }
    }
    out
}

fn file_uri_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode(rest);
    // file:///C:/x on Windows
    let trimmed = match decoded.as_bytes() {
        [b'/', _, b':', ..] => decoded[1..].to_string(),
        _ => decoded,
    };
    Some(trimmed)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(b) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The user's words from a `USER_INPUT` step, without the
/// `<USER_REQUEST>` wrapper and the metadata blocks after it.
pub fn user_request(content: &str) -> String {
    let inner = content
        .split_once("<USER_REQUEST>")
        .map(|(_, rest)| rest.split_once("</USER_REQUEST>").map_or(rest, |(r, _)| r))
        .unwrap_or(content);
    inner.trim().to_string()
}

/// Tokens of one model step. `input_tokens` is the uncached prompt.
pub fn step_usage(step: &Value) -> Option<TokenUsage> {
    let n = |k: &str| step.get(k).and_then(Value::as_u64);
    let (input, output) = (n("input_tokens"), n("output_tokens"));
    if input.is_none() && output.is_none() {
        return None;
    }
    Some(TokenUsage {
        input: input.unwrap_or(0),
        // Billed as output; only added when reported apart from it.
        output: output.unwrap_or(0) + n("thinking_tokens").unwrap_or(0),
        cache_read: n("cache_read_tokens").unwrap_or(0),
        cache_creation: 0,
        cache_creation_1h: 0,
    })
}

pub fn parse_ts(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis())
}

#[derive(Default, Clone)]
pub struct Cache {
    entries: Arc<Mutex<HashMap<PathBuf, CacheEntry>>>,
}

struct CacheEntry {
    stamp: Vec<(PathBuf, Option<SystemTime>)>,
    session: Option<Session>,
}

impl Cache {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn scan_all(cache: &Cache) -> Result<Vec<Session>> {
    let roots = roots();
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let logs = log_dirs(&roots);
    let mut workspaces: Option<HashMap<String, Vec<String>>> = None;
    let mut entries = cache.entries.lock().unwrap();
    let mut out = Vec::new();
    let mut ids = HashSet::new();
    let live: HashSet<PathBuf> = logs.iter().map(|(_, p)| p.clone()).collect();
    entries.retain(|p, _| live.contains(p));
    for (id, dir) in &logs {
        let stamp: Vec<_> = step_files(dir)
            .into_iter()
            .map(|f| {
                let m = f.metadata().and_then(|m| m.modified()).ok();
                (f, m)
            })
            .collect();
        if entries.get(dir).is_none_or(|e| e.stamp != stamp) {
            let ws = workspaces.get_or_insert_with(|| self::workspaces(&roots));
            let session = parse_conversation(id, dir, ws.get(id).map(Vec::as_slice).unwrap_or(&[]));
            entries.insert(dir.clone(), CacheEntry { stamp, session });
        }
        if let Some(s) = entries.get(dir).and_then(|e| e.session.clone()) {
            if ids.insert(s.id.clone()) {
                out.push(s);
            }
        }
    }
    Ok(out)
}

pub fn parse_conversation(id: &str, logs: &Path, workspaces: &[String]) -> Option<Session> {
    let steps = read_steps(logs);
    let mut usage = TokenUsage::default();
    let mut cost = 0.0;
    let mut cost_by_day: BTreeMap<chrono::NaiveDate, f64> = BTreeMap::new();
    let mut cost_by_slot = SlotSpend::new();
    let (mut start, mut end): (Option<i64>, Option<i64>) = (None, None);
    let mut model: Option<String> = None;
    let mut first_prompt = None;
    let mut messages = 0u32;
    let mut users = 0u32;
    let mut tool_uses: BTreeMap<String, u32> = BTreeMap::new();
    let mut tool_sequences: BTreeMap<String, u32> = BTreeMap::new();
    let mut last_tool: Option<String> = None;
    let mut files_edited: BTreeMap<String, u32> = BTreeMap::new();
    let mut bash_commands: BTreeMap<String, u32> = BTreeMap::new();

    for step in &steps {
        let ts = step.get("created_at").and_then(Value::as_str).and_then(parse_ts);
        if let Some(t) = ts {
            start = Some(start.map_or(t, |s| s.min(t)));
            end = Some(end.map_or(t, |e| e.max(t)));
        }
        match step.get("type").and_then(Value::as_str).unwrap_or("") {
            "USER_INPUT" => {
                users += 1;
                messages += 1;
                if first_prompt.is_none() {
                    first_prompt = step
                        .get("content")
                        .and_then(Value::as_str)
                        .map(user_request)
                        .filter(|p| !p.is_empty());
                }
            }
            "PLANNER_RESPONSE" => messages += 1,
            _ => {}
        }
        if let Some(u) = step_usage(step) {
            let m = step.get("model").and_then(Value::as_str).unwrap_or("gemini-4-hydrogen");
            model = Some(m.to_string());
            let c = pricing::gemini_cost_of(m, &u, ts);
            cost += c;
            usage.input += u.input;
            usage.output += u.output;
            usage.cache_read += u.cache_read;
            if let (Some(t), true) = (ts, c > 0.0) {
                *cost_by_slot.entry(t.div_euclid(SPEND_SLOT_MS) * SPEND_SLOT_MS).or_insert(0.0) += c;
                if let Some(day) = DateTime::<Utc>::from_timestamp_millis(t).map(|d| d.with_timezone(&Local).date_naive()) {
                    *cost_by_day.entry(day).or_insert(0.0) += c;
                }
            }
        }
        for call in step.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
            let Some(name) = call.get("name").and_then(Value::as_str) else { continue };
            let tool = super::tool_names::canonical(name);
            *tool_uses.entry(tool.clone()).or_insert(0) += 1;
            if let Some(prev) = last_tool.replace(tool.clone()) {
                *tool_sequences.entry(format!("{prev}→{tool}")).or_insert(0) += 1;
            }
            let args = tool_args(call);
            match tool.as_str() {
                "Edit" | "Write" => {
                    if let Some(p) = ["TargetFile", "file_path", "path", "AbsolutePath"]
                        .iter()
                        .find_map(|k| args.get(*k).and_then(Value::as_str))
                    {
                        *files_edited.entry(p.to_string()).or_insert(0) += 1;
                    }
                }
                "Bash" => {
                    if let Some(first) = ["CommandLine", "command", "Command"]
                        .iter()
                        .find_map(|k| args.get(*k).and_then(Value::as_str))
                        .and_then(|c| c.split_whitespace().next())
                    {
                        *bash_commands.entry(first.to_string()).or_insert(0) += 1;
                    }
                }
                _ => {}
            }
        }
    }
    if users == 0 {
        return None;
    }

    // One folder names the project; the desktop app's conversations often
    // list every open workspace, which names none.
    let project_path = match workspaces {
        [one] => Some(one.clone()),
        _ => None,
    };
    let project_name = match &project_path {
        Some(p) => Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()),
        None => Some("Antigravity".to_string()),
    };

    Some(Session {
        host: None,
        agent: crate::agents::Agent::Antigravity.id().to_string(),
        id: id.to_string(),
        project_path,
        project_name,
        branch: None,
        model,
        start_ts: start.unwrap_or(0),
        end_ts: end.or(start).unwrap_or(0),
        message_count: messages,
        first_prompt,
        usage,
        cost_usd: cost,
        cost_by_day,
        cost_by_slot,
        subagent_count: 0,
        subagent_cost_usd: 0.0,
        cost_by_branch: Default::default(),
        tool_uses,
        tool_errors: 0,
        tool_errors_by_name: Default::default(),
        tool_sequences,
        files_edited,
        bash_commands,
    })
}

/// A conversation's events for Session replay and Transcripts.
pub fn detail(id: &str) -> Option<crate::models::SessionDetail> {
    let roots = roots();
    let (_, logs) = log_dirs(&roots).into_iter().find(|(cid, _)| cid == id)?;
    let ws = workspaces(&roots);
    let session = parse_conversation(id, &logs, ws.get(id).map(Vec::as_slice).unwrap_or(&[]))?;
    Some(super::tool_names::detail(session, read_events(&logs)))
}

/// A tool step's output without the `Created At:` / `Completed At:` lines
/// Antigravity puts in front of it.
fn result_body(content: &str) -> String {
    content
        .lines()
        .skip_while(|l| l.starts_with("Created At:") || l.starts_with("Completed At:"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

pub fn read_events(logs: &Path) -> Vec<crate::models::SessionEvent> {
    use super::tool_names::{canonical, clip, summarize};
    use crate::models::SessionEvent;
    let mut out = Vec::new();
    for step in read_steps(logs) {
        let ts = step.get("created_at").and_then(Value::as_str).and_then(parse_ts).unwrap_or(0);
        let content = step.get("content").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let empty = |kind: &str| SessionEvent {
            ts,
            kind: kind.into(),
            text: None,
            tool_name: None,
            tool_summary: None,
            tool_result: None,
            is_error: false,
        };
        let kind = step.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "USER_INPUT" => {
                let text = user_request(&content);
                if !text.is_empty() {
                    out.push(SessionEvent { text: Some(text), ..empty("user") });
                }
            }
            "PLANNER_RESPONSE" => {
                if !content.is_empty() {
                    out.push(SessionEvent { text: Some(content.clone()), ..empty("assistant") });
                }
                for call in step.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let tool = canonical(call.get("name").and_then(Value::as_str).unwrap_or(""));
                    let summary = summarize(&tool, &tool_args(call));
                    out.push(SessionEvent { tool_name: Some(tool), tool_summary: Some(summary), ..empty("tool_use") });
                }
            }
            // Anything else the system logged after a call is its outcome.
            "" | "CHECKPOINT" => {}
            _ if !content.is_empty() => {
                let status = step.get("status").and_then(Value::as_str).unwrap_or("");
                out.push(SessionEvent {
                    tool_result: Some(clip(&result_body(&content), 2000)),
                    is_error: matches!(status, "ERROR" | "FAILED" | "CANCELED"),
                    ..empty("tool_result")
                });
            }
            _ => {}
        }
    }
    out
}

/// A tool call's arguments, which arrive as an object or a JSON string.
pub fn tool_args(call: &Value) -> Value {
    match call.get("args") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_results_drop_their_timestamp_header() {
        // A real `run_command` result, 2026-12-02.
        let raw = "Created At: 2026-12-02T07:38:59-05:00\nCompleted At: 2026-12-02T07:38:59-05:00\nCreated At: 2026-12-02T07:38:59-05:00\nCompleted At: 2026-12-02T07:38:59-05:00\nCommand exited with code 0.\n\nCommand output:\nok";
        assert_eq!(result_body(raw), "Command exited with code 0.\n\nCommand output:\nok");
        assert_eq!(result_body("OK"), "OK");
    }

    /// From a real `agy` conversation (CLI 1.5.21).
    const STEPS: &str = concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-01T22:19:30Z","content":"<USER_REQUEST>\nHello!\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-01T17:19:30-05:00.\n</ADDITIONAL_METADATA>"}"#, "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-01T22:19:30Z","model":"gemini-4-hydrogen-high","input_tokens":28348,"cache_read_tokens":0,"output_tokens":47,"content":"Hello! How can I help you with ListerGenius today?"}"#, "\n",
    );

    fn logs_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (name, body) in files {
            let p = root.path().join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        root
    }

    #[test]
    fn prices_each_model_step() {
        let logs = logs_with(&[("transcript.jsonl", STEPS), ("transcript_full.jsonl", STEPS)]);
        let s = parse_conversation("61f151db", logs.path(), &["/work/listergenius-site".into()]).unwrap();
        assert_eq!(s.agent, "antigravity");
        assert_eq!(s.project_name.as_deref(), Some("listergenius-site"));
        assert_eq!(s.model.as_deref(), Some("gemini-4-hydrogen-high"));
        assert_eq!((s.usage.input, s.usage.output), (28_348, 47));
        assert!((s.cost_usd - 0.0428745).abs() < 1e-9, "{}", s.cost_usd);
        assert_eq!(s.first_prompt.as_deref(), Some("Hello!"));
        assert_eq!(s.message_count, 2);
    }

    #[test]
    fn chunks_and_full_transcript_count_each_step_once() {
        let (a, b) = STEPS.split_at(STEPS.find('\n').unwrap() + 1);
        let logs = logs_with(&[
            ("transcript_full.jsonl", b),
            ("chunks/transcript_full/00000000.jsonl", a),
            ("chunks/transcript_full/00000001.jsonl", STEPS),
        ]);
        let s = parse_conversation("x", logs.path(), &[]).unwrap();
        assert_eq!(s.usage.input, 28_348);
        assert_eq!(s.project_name.as_deref(), Some("Antigravity"));
    }

    #[test]
    fn workspace_uris_decode() {
        assert_eq!(file_uri_path("file:///Users/me/My%20Site").as_deref(), Some("/Users/me/My Site"));
        assert_eq!(file_uri_path("file:///C:/work/app").as_deref(), Some("C:/work/app"));
        assert_eq!(file_uri_path("https://x"), None);
    }

    #[test]
    fn counts_tool_calls_with_string_or_object_args() {
        let steps = concat!(
            r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-01T22:00:00Z","content":"<USER_REQUEST>fix it</USER_REQUEST>"}"#, "\n",
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-01T22:00:01Z","tool_calls":[{"name":"run_command","args":"{\"CommandLine\":\"npm test\"}"},{"name":"replace_file_content","args":{"TargetFile":"/w/a.ts"}}]}"#, "\n",
        );
        let logs = logs_with(&[("transcript.jsonl", steps)]);
        let s = parse_conversation("t", logs.path(), &[]).unwrap();
        assert_eq!(s.tool_uses.get("Bash"), Some(&1));
        assert_eq!(s.bash_commands.get("npm"), Some(&1));
        assert_eq!(s.files_edited.get("/w/a.ts"), Some(&1));
        assert_eq!(s.cost_usd, 0.0);
    }

    /// `cargo test -p lunopeak-core antigravity_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn antigravity_live() {
        for s in scan_all(&Cache::new()).unwrap() {
            println!(
                "{} {:?} {:?} ${:.6} in={} read={} out={} msgs={} tools={:?} prompt={:?}",
                s.id, s.project_name, s.model, s.cost_usd, s.usage.input, s.usage.cache_read,
                s.usage.output, s.message_count, s.tool_uses, s.first_prompt
            );
        }
    }
}
