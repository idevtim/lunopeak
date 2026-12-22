use crate::models::{
    CommandEntry, CostBreakdown, CostBucket, CostTotals, DayBucket, ErrorEntry, FileEntry,
    ModelUsage, RepoCost, RepoCostDetail, SequenceEntry, Session, SessionDetail, SessionEvent,
    SessionStats, SlotSpend, TokenUsage, BranchSpend, ToolBreakdown, ToolStats, TranscriptMatch,
};
use crate::models::SPEND_SLOT_MS;
use crate::pricing;
use anyhow::Result;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDate, Timelike, Utc};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use rayon::prelude::*;

fn projects_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join("projects"))
}

// ── Cache ──────────────────────────────────────────────────────────────
//
// Parsing the JSONL is the expensive part of every session-related query —
// seconds for a few GB of transcripts. We keep a cache keyed by (path,
// mtime): on each scan we stat every .jsonl in ~/.claude/projects/* — cheap —
// and only re-parse files whose mtime changed (or were never seen), in
// parallel. Files that no longer exist are evicted.
//
// The cache is persisted to `sessions-cache.json` in the app dir so a cold
// start (the window *and* the menu-bar agent, which each have their own
// process) only re-parses what changed since the last run instead of every
// transcript ever written.

/// Clone is cheap — internally an Arc — so the cache can move into
/// `spawn_blocking` closures without giving up the shared state.
#[derive(Default, Clone)]
pub struct Cache {
    inner: Arc<Mutex<CacheState>>,
}

#[derive(Default)]
struct CacheState {
    /// Whether the disk cache has been read into `entries` yet. Deferred to
    /// the first scan so app startup never blocks on it.
    hydrated: bool,
    entries: HashMap<PathBuf, CacheEntry>,
}

struct CacheEntry {
    stamp: Stamp,
    /// `None` for a transcript with no session in it (no timestamps, an
    /// empty file) — cached too, so it isn't re-read on every scan.
    session: Option<Session>,
}

/// Newest mtime across a session's main transcript and its subagent
/// transcripts, plus the subagent file count — so a subagent finishing (or a
/// new one spawning) re-parses the parent even if the main file is untouched.
type Stamp = (SystemTime, usize);

/// Bumped with the app version, so any release that changes what
/// `parse_session_file` extracts re-parses once instead of serving stale
/// sessions. Bump the suffix for parser changes made between releases.
const DISK_CACHE_VERSION: &str = concat!(env!("LUNOPEAK_VERSION"), "/5");

/// On-disk row: `Session::cost_by_day`, `cost_by_branch` and `cost_by_slot`
/// are `#[serde(skip)]` (kept off IPC), so they travel alongside the session
/// rather than inside it.
type DiskRow = (
    PathBuf,
    Stamp,
    Option<Session>,
    BTreeMap<NaiveDate, f64>,
    BranchSpend,
    SlotSpend,
);

impl Cache {
    pub fn new() -> Self {
        Self::default()
    }
}

fn disk_cache_file() -> Option<PathBuf> {
    Some(crate::statusline::app_dir()?.join("sessions-cache.json"))
}

fn read_disk_cache() -> HashMap<PathBuf, CacheEntry> {
    let Some(raw) = disk_cache_file().and_then(|p| std::fs::read(p).ok()) else {
        return HashMap::new();
    };
    match serde_json::from_slice::<(String, Vec<DiskRow>)>(&raw) {
        Ok((version, rows)) if version == DISK_CACHE_VERSION => rows
            .into_iter()
            .map(|(path, stamp, mut session, cost_by_day, cost_by_branch, cost_by_slot)| {
                if let Some(s) = session.as_mut() {
                    s.cost_by_day = cost_by_day;
                    s.cost_by_branch = cost_by_branch;
                    s.cost_by_slot = cost_by_slot;
                }
                (path, CacheEntry { stamp, session })
            })
            .collect(),
        _ => HashMap::new(),
    }
}

fn write_disk_cache(entries: &HashMap<PathBuf, CacheEntry>) {
    let Some(path) = disk_cache_file() else {
        return;
    };
    let no_days = BTreeMap::new();
    let no_branches = BranchSpend::new();
    let no_slots = SlotSpend::new();
    let rows: Vec<_> = entries
        .iter()
        .map(|(p, e)| {
            let days = e.session.as_ref().map_or(&no_days, |s| &s.cost_by_day);
            let branches = e.session.as_ref().map_or(&no_branches, |s| &s.cost_by_branch);
            let slots = e.session.as_ref().map_or(&no_slots, |s| &s.cost_by_slot);
            (p, &e.stamp, &e.session, days, branches, slots)
        })
        .collect();
    let Ok(payload) = serde_json::to_vec(&(DISK_CACHE_VERSION, rows)) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Write-then-rename, pid-suffixed: the window and menu-bar processes
    // share this file, and a reader must never see half of it.
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, payload).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn parse_session_file(path: &Path, subagents: &[PathBuf]) -> Option<Session> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut start_ts: Option<i64> = None;
    let mut end_ts: Option<i64> = None;
    let mut cwd: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut model: Option<String> = None;
    let mut messages = 0u32;
    let mut usage = TokenUsage::default();
    let mut cost = 0.0_f64;
    let mut cost_by_day: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    let mut cost_by_slot = SlotSpend::new();
    let mut cost_by_branch = BranchSpend::new();
    // Branch of the latest line that named one; a turn without `gitBranch`
    // is billed to it.
    let mut cur_branch: Option<String> = None;
    let mut first_prompt: Option<String> = None;
    let mut tool_uses: BTreeMap<String, u32> = BTreeMap::new();
    let mut tool_errors = 0u32;
    let mut tool_errors_by_name: BTreeMap<String, u32> = BTreeMap::new();
    let mut tool_sequences: BTreeMap<String, u32> = BTreeMap::new();
    let mut files_edited: BTreeMap<String, u32> = BTreeMap::new();
    let mut bash_commands: BTreeMap<String, u32> = BTreeMap::new();
    // Maps tool_use_id → tool_name so tool_result errors can be attributed
    // back to the tool that emitted them.
    let mut tool_use_index: HashMap<String, String> = HashMap::new();
    let mut prev_tool: Option<String> = None;
    let mut billed: HashSet<String> = HashSet::new();

    for line in reader.lines().map_while(Result::ok) {
        if line.is_empty() {
            continue;
        }
        let Ok(value): Result<serde_json::Value, _> = serde_json::from_str(&line) else {
            continue;
        };

        let timestamp = value
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(parse_iso_ts);
        if let Some(ts) = timestamp {
            start_ts = Some(start_ts.map_or(ts, |s| s.min(ts)));
            end_ts = Some(end_ts.map_or(ts, |e| e.max(ts)));
        }
        if cwd.is_none() {
            cwd = value
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }
        if session_id.is_none() {
            session_id = value
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }
        if let Some(b) = value.get("gitBranch").and_then(|v| v.as_str()) {
            if branch.is_none() {
                branch = Some(b.to_string());
            }
            if cur_branch.as_deref() != Some(b) {
                cur_branch = Some(b.to_string());
            }
        }

        let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if kind == "user" || kind == "assistant" {
            messages += 1;
        }

        if kind == "user" && first_prompt.is_none() {
            if let Some(text) = value
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(extract_first_user_text)
            {
                first_prompt = Some(text);
            }
        }

        if kind == "assistant" {
            let msg = value.get("message");
            if model.is_none() {
                model = msg
                    .and_then(|m| m.get("model"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
            if let Some(u) = msg
                .and_then(|m| m.get("usage"))
                .filter(|_| first_billing(&mut billed, &value))
            {
                let turn = turn_usage(u);
                if let Some(m) = msg.and_then(|m| m.get("model")).and_then(|v| v.as_str()) {
                    let turn_cost = pricing::cost_at_speed(m, &turn, turn_speed(u), timestamp.or(start_ts));
                    cost += turn_cost;
                    // Attribute this message's spend to the local day it
                    // happened on, so a midnight-crossing or resumed session
                    // doesn't dump its whole cost on `start_ts`. Fall back to
                    // the session's first-seen day if a line lacks a timestamp.
                    if let Some(ts) = timestamp.or(start_ts) {
                        add_day_spend(&mut cost_by_day, &mut cost_by_slot, ts, turn_cost);
                    }
                    if let (Some(b), Some(ts)) = (cur_branch.as_deref(), timestamp.or(start_ts)) {
                        add_branch_spend(&mut cost_by_branch, b, ts, turn_cost);
                    }
                }
                add_usage(&mut usage, &turn);
            }
            if let Some(blocks) = msg
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in blocks {
                    let bty = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if bty != "tool_use" {
                        continue;
                    }
                    let Some(name) = block.get("name").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    *tool_uses.entry(name.to_string()).or_insert(0) += 1;

                    if let Some(id) = block.get("id").and_then(|v| v.as_str()) {
                        tool_use_index.insert(id.to_string(), name.to_string());
                    }

                    if let Some(prev) = &prev_tool {
                        let key = format!("{prev}\u{2192}{name}");
                        *tool_sequences.entry(key).or_insert(0) += 1;
                    }
                    prev_tool = Some(name.to_string());

                    let input = block.get("input");
                    match name {
                        "Edit" | "Write" | "NotebookEdit" => {
                            if let Some(fp) = input
                                .and_then(|i| i.get("file_path"))
                                .and_then(|v| v.as_str())
                            {
                                *files_edited.entry(fp.to_string()).or_insert(0) += 1;
                            }
                        }
                        "Bash" => {
                            if let Some(cmd) = input
                                .and_then(|i| i.get("command"))
                                .and_then(|v| v.as_str())
                            {
                                if let Some(first) = first_token(cmd) {
                                    *bash_commands.entry(first).or_insert(0) += 1;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        } else if kind == "user" {
            // Tool results come back as user-role content blocks with type=tool_result.
            if let Some(blocks) = value
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in blocks {
                    if block.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                        continue;
                    }
                    let is_error = block
                        .get("is_error")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !is_error {
                        continue;
                    }
                    tool_errors += 1;
                    let id = block.get("tool_use_id").and_then(|v| v.as_str());
                    if let Some(id) = id {
                        if let Some(tool_name) = tool_use_index.get(id) {
                            *tool_errors_by_name.entry(tool_name.clone()).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
    }

    let mut subagent_cost = 0.0_f64;
    for sub in subagents {
        subagent_cost += add_subagent_spend(
            sub,
            &mut usage,
            Some((&mut cost_by_day, &mut cost_by_slot)),
            Some((&mut cost_by_branch, cur_branch.as_deref())),
        );
    }
    cost += subagent_cost;

    let session_id =
        session_id.or_else(|| path.file_stem().map(|s| s.to_string_lossy().to_string()))?;

    Some(Session {
        host: None,
        agent: crate::agents::Agent::Claude.id().to_string(),
        id: session_id,
        project_name: cwd.as_deref().and_then(|p| {
            Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
        }),
        project_path: cwd,
        branch,
        model,
        start_ts: start_ts.unwrap_or(0),
        end_ts: end_ts.unwrap_or(0),
        message_count: messages,
        first_prompt,
        usage,
        cost_usd: cost,
        cost_by_day,
        cost_by_slot,
        subagent_count: subagents.len() as u32,
        subagent_cost_usd: subagent_cost,
        cost_by_branch,
        tool_uses,
        tool_errors,
        tool_errors_by_name,
        tool_sequences,
        files_edited,
        bash_commands,
    })
}

fn turn_usage(u: &serde_json::Value) -> TokenUsage {
    let n = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_u64()).unwrap_or(0);
    TokenUsage {
        input: n(u.get("input_tokens")),
        output: n(u.get("output_tokens")),
        cache_read: n(u.get("cache_read_input_tokens")),
        cache_creation: n(u.get("cache_creation_input_tokens")),
        cache_creation_1h: n(u
            .get("cache_creation")
            .and_then(|c| c.get("ephemeral_1h_input_tokens"))),
    }
}

/// "standard" or "fast"; absent in older transcripts.
fn turn_speed(u: &serde_json::Value) -> Option<&str> {
    u.get("speed").and_then(|v| v.as_str())
}

/// Claude Code writes one transcript line per content block of an API
/// response (thinking, text, each tool call), and every one of them repeats
/// the response's full `usage`. Bill only the first line of each
/// `(message.id, requestId)`; a line without a message id is always billed.
/// Repeats sit in the same file, so one set per transcript is enough.
pub(crate) fn first_billing(seen: &mut HashSet<String>, line: &serde_json::Value) -> bool {
    let Some(id) = line.get("message").and_then(|m| m.get("id")).and_then(|v| v.as_str()) else {
        return true;
    };
    let req = line.get("requestId").and_then(|v| v.as_str()).unwrap_or("");
    seen.insert(format!("{id}\u{0}{req}"))
}

fn add_usage(total: &mut TokenUsage, turn: &TokenUsage) {
    total.input += turn.input;
    total.output += turn.output;
    total.cache_read += turn.cache_read;
    total.cache_creation += turn.cache_creation;
    total.cache_creation_1h += turn.cache_creation_1h;
}

/// Subagent transcripts belonging to a main session file. Claude Code writes
/// each Task/Agent run to `<project>/<session-id>/subagents/agent-<id>.jsonl`
/// (next to an `agent-<id>.meta.json`, read by `subagent_run` and the live scanner),
/// and each agent a Workflow starts one level deeper, under
/// `subagents/workflows/<run id>/`. The parent transcript only records a
/// subagent's final result, never its tokens. Sorted for a stable cache stamp.
pub fn subagent_files(session_file: &Path) -> Vec<PathBuf> {
    let Some(stem) = session_file.file_stem() else {
        return Vec::new();
    };
    let mut files = subagent_transcripts(&session_file.with_file_name(stem).join("subagents"));
    files.sort();
    files
}

/// Every `agent-*.jsonl` in a session's `subagents/` folder plus those in
/// each `subagents/workflows/<run id>/` folder, which also holds the run's
/// `journal.jsonl` (not a transcript, so the `agent-` prefix matters). Unsorted.
pub fn subagent_transcripts(dir: &Path) -> Vec<PathBuf> {
    fn jsonl_in(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        out.extend(entries.flatten().map(|e| e.path()).filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("agent-") && n.ends_with(".jsonl"))
        }));
    }
    let mut files = Vec::new();
    jsonl_in(dir, &mut files);
    if let Ok(runs) = std::fs::read_dir(dir.join("workflows")) {
        for run in runs.flatten() {
            if run.file_type().is_ok_and(|t| t.is_dir()) {
                jsonl_in(&run.path(), &mut files);
            }
        }
    }
    files
}

/// One subagent's row in a session replay: what it was asked to do (from
/// its `.meta.json`), when it ran, and how many tool calls it made.
fn subagent_run(path: &Path, cost_usd: f64) -> crate::models::SubagentRun {
    let meta = super::live::read_subagent_meta(path);
    let mut started: Option<i64> = None;
    let mut ended: i64 = 0;
    let mut tool_calls = 0u32;
    // Prefer the transcript's model, as the live scanner does.
    let mut model: Option<String> = None;
    if let Ok(file) = File::open(path) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if let Some(ts) = v.get("timestamp").and_then(|t| t.as_str()).and_then(parse_iso_ts) {
                started.get_or_insert(ts);
                ended = ended.max(ts);
            }
            if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
                continue;
            }
            let msg = v.get("message");
            if let Some(m) = msg
                .and_then(|m| m.get("model"))
                .and_then(|m| m.as_str())
                .filter(|m| *m != "<synthetic>")
            {
                model = Some(m.to_string());
            }
            if let Some(blocks) = msg.and_then(|m| m.get("content")).and_then(|c| c.as_array()) {
                tool_calls += blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
                    .count() as u32;
            }
        }
    }
    // Claude Code only marks a run finished when it ends cleanly; one whose
    // session was killed (or that predates the marker) never gets it, so a
    // transcript quiet for longer than the live window counts as finished.
    let quiet = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| {
            t.elapsed()
                .is_ok_and(|age| age > super::live::RECENT_WINDOW)
        })
        .unwrap_or(true);
    crate::models::SubagentRun {
        id: super::live::subagent_id(path).unwrap_or_default(),
        agent_type: meta.agent_type,
        description: meta.description,
        model: model.or(meta.model),
        started_ts: started.unwrap_or(0),
        end_ts: ended,
        tool_calls,
        cost_usd,
        finished: meta.finished || quiet,
    }
}

/// Fold one subagent transcript's assistant-turn spend into the parent's
/// totals. Only tokens and cost roll up — messages, tools and edits stay
/// main-thread so the session's shape still reads as the conversation the
/// user had. Returns the USD added.
fn add_subagent_spend(
    path: &Path,
    usage: &mut TokenUsage,
    // Per-day totals (local time) and their UTC slots.
    mut cost_by_day: Option<(&mut BTreeMap<NaiveDate, f64>, &mut SlotSpend)>,
    // Per-branch totals, and the parent's branch for turns that lack one.
    mut cost_by_branch: Option<(&mut BranchSpend, Option<&str>)>,
) -> f64 {
    let Ok(file) = File::open(path) else {
        return 0.0;
    };
    let mut cost = 0.0;
    let mut billed: HashSet<String> = HashSet::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        // Cheap pre-filter: most lines are tool results and user turns.
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(value): Result<serde_json::Value, _> = serde_json::from_str(&line) else {
            continue;
        };
        if value.get("type").and_then(|v| v.as_str()) != Some("assistant")
            || !first_billing(&mut billed, &value)
        {
            continue;
        }
        let msg = value.get("message");
        let Some(u) = msg.and_then(|m| m.get("usage")) else {
            continue;
        };
        let turn = turn_usage(u);
        add_usage(usage, &turn);
        let Some(m) = msg.and_then(|m| m.get("model")).and_then(|v| v.as_str()) else {
            continue;
        };
        let ts = value
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(parse_iso_ts);
        let turn_cost = pricing::cost_at_speed(m, &turn, turn_speed(u), ts);
        cost += turn_cost;
        if let (Some((days, slots)), Some(ts)) = (cost_by_day.as_mut(), ts) {
            add_day_spend(days, slots, ts, turn_cost);
        }
        if let Some((branches, fallback)) = cost_by_branch.as_mut() {
            let b = value.get("gitBranch").and_then(|v| v.as_str()).or(*fallback);
            if let (Some(b), Some(ts)) = (b, ts) {
                add_branch_spend(branches, b, ts, turn_cost);
            }
        }
    }
    cost
}

/// A real branch name: Claude Code writes "HEAD" for a detached checkout and
/// an empty string outside a repo.
fn is_named_branch(b: &str) -> bool {
    !b.is_empty() && b != "HEAD"
}

/// `Session::cost_by_branch` granularity. Fine enough that work carrying on
/// right after a PR merges isn't billed to it, coarse enough to keep the
/// disk cache small.
const BRANCH_BUCKET_MS: i64 = 60_000;

fn add_branch_spend(spend: &mut BranchSpend, branch: &str, ts: i64, cost: f64) {
    if !is_named_branch(branch) {
        return;
    }
    let minute = ts.div_euclid(BRANCH_BUCKET_MS) * BRANCH_BUCKET_MS;
    *spend.entry(branch.to_string()).or_default().entry(minute).or_insert(0.0) += cost;
}

/// Splits a Bash command string into the first meaningful token. Drops common
/// shell prefixes like `sudo`, env-var assignments, and noisy redirections so
/// `npm run build` and `sudo npm run build` both bucket as `npm`.
fn first_token(cmd: &str) -> Option<String> {
    for raw in cmd.split_whitespace() {
        // Skip env-var assignments: FOO=bar
        if raw.contains('=') && !raw.starts_with('-') {
            continue;
        }
        // Skip common prepended commands.
        if matches!(raw, "sudo" | "time" | "nice" | "ionice" | "env") {
            continue;
        }
        return Some(raw.to_string());
    }
    None
}

/// Extracts the first plain-text segment from a user message's content blob.
fn extract_first_user_text(content: &serde_json::Value) -> Option<String> {
    let raw = match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts.iter().find_map(|p| {
            if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                p.get("text").and_then(|t| t.as_str()).map(str::to_string)
            } else {
                None
            }
        })?,
        _ => return None,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(280).collect();
    Some(if truncated.len() < trimmed.len() {
        format!("{truncated}…")
    } else {
        truncated
    })
}

fn parse_iso_ts(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc).timestamp_millis())
}

/// Locate a session JSONL by its sessionId. We recognize a match either by
/// the embedded sessionId field or by the filename stem.
fn find_session_file(id: &str) -> Option<PathBuf> {
    let root = projects_dir()?;
    if !root.is_dir() {
        return None;
    }
    for project in std::fs::read_dir(&root).ok()?.flatten() {
        let pdir = project.path();
        if !pdir.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&pdir).ok()?.flatten() {
            let p = file.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if p.file_stem().and_then(|s| s.to_str()) == Some(id) {
                return Some(p);
            }
        }
    }
    None
}

const TOOL_RESULT_TRUNCATE: usize = 800;
const TEXT_TRUNCATE: usize = 4000;

/// Parse a JSONL transcript into the rich event-by-event view used by the
/// Session Replay screen. Returns None if the file can't be opened.
pub fn scan_detail(id: &str) -> Option<SessionDetail> {
    let path = find_session_file(id)?;
    let file = File::open(&path).ok()?;
    let reader = BufReader::new(file);

    let mut start_ts: Option<i64> = None;
    let mut end_ts: Option<i64> = None;
    let mut cwd: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut model: Option<String> = None;
    let mut messages = 0u32;
    let mut usage = TokenUsage::default();
    let mut cost = 0.0_f64;
    let mut first_prompt: Option<String> = None;
    let mut events: Vec<SessionEvent> = Vec::new();
    let mut files_modified: Vec<String> = Vec::new();
    let mut files_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut billed: HashSet<String> = HashSet::new();

    for line in reader.lines().map_while(Result::ok) {
        if line.is_empty() {
            continue;
        }
        let Ok(value): Result<serde_json::Value, _> = serde_json::from_str(&line) else {
            continue;
        };

        let ts = value
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(parse_iso_ts)
            .unwrap_or(0);
        if ts != 0 {
            start_ts = Some(start_ts.map_or(ts, |s| s.min(ts)));
            end_ts = Some(end_ts.map_or(ts, |e| e.max(ts)));
        }
        if cwd.is_none() {
            cwd = value
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }
        if session_id.is_none() {
            session_id = value
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }
        if branch.is_none() {
            branch = value
                .get("gitBranch")
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }

        let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "user" => {
                messages += 1;
                let content = value.get("message").and_then(|m| m.get("content"));
                if let Some(text) = extract_text(content) {
                    if first_prompt.is_none() {
                        first_prompt = Some(truncate_chars(&text, 280));
                    }
                    events.push(SessionEvent {
                        ts,
                        kind: "user".into(),
                        text: Some(truncate_chars(&text, TEXT_TRUNCATE)),
                        tool_name: None,
                        tool_summary: None,
                        tool_result: None,
                        is_error: false,
                    });
                }
                // Tool results come back as user-role content blocks.
                if let Some(blocks) = content.and_then(|c| c.as_array()) {
                    for block in blocks {
                        if block.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                            continue;
                        }
                        let body = extract_tool_result(block);
                        let is_error = block
                            .get("is_error")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        events.push(SessionEvent {
                            ts,
                            kind: "tool_result".into(),
                            text: None,
                            tool_name: None,
                            tool_summary: None,
                            tool_result: body,
                            is_error,
                        });
                    }
                }
            }
            "assistant" => {
                messages += 1;
                let msg = value.get("message");
                if model.is_none() {
                    model = msg
                        .and_then(|m| m.get("model"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                }
                if let Some(u) = msg
                    .and_then(|m| m.get("usage"))
                    .filter(|_| first_billing(&mut billed, &value))
                {
                    let turn = turn_usage(u);
                    if let Some(m) = msg.and_then(|m| m.get("model")).and_then(|v| v.as_str()) {
                        cost += pricing::cost_at_speed(m, &turn, turn_speed(u), Some(ts));
                    }
                    add_usage(&mut usage, &turn);
                }
                let blocks = msg
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array());
                if let Some(blocks) = blocks {
                    for block in blocks {
                        let bty = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        match bty {
                            "text" => {
                                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                                    let trimmed = text.trim();
                                    if !trimmed.is_empty() {
                                        events.push(SessionEvent {
                                            ts,
                                            kind: "assistant".into(),
                                            text: Some(truncate_chars(trimmed, TEXT_TRUNCATE)),
                                            tool_name: None,
                                            tool_summary: None,
                                            tool_result: None,
                                            is_error: false,
                                        });
                                    }
                                }
                            }
                            "tool_use" => {
                                let tool_name = block
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let input = block
                                    .get("input")
                                    .cloned()
                                    .unwrap_or(serde_json::Value::Null);
                                let summary = summarize_tool(&tool_name, &input);
                                if matches!(tool_name.as_str(), "Edit" | "Write" | "NotebookEdit") {
                                    if let Some(fp) =
                                        input.get("file_path").and_then(|v| v.as_str())
                                    {
                                        if files_seen.insert(fp.to_string()) {
                                            files_modified.push(fp.to_string());
                                        }
                                    }
                                }
                                events.push(SessionEvent {
                                    ts,
                                    kind: "tool_use".into(),
                                    text: None,
                                    tool_name: Some(tool_name),
                                    tool_summary: Some(summary),
                                    tool_result: None,
                                    is_error: false,
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let subagents = subagent_files(&path);
    let mut subagent_cost = 0.0_f64;
    let mut runs = Vec::with_capacity(subagents.len());
    for sub in &subagents {
        let run_cost = add_subagent_spend(sub, &mut usage, None, None);
        subagent_cost += run_cost;
        runs.push(subagent_run(sub, run_cost));
    }
    runs.sort_by_key(|r| r.started_ts);
    cost += subagent_cost;

    let resolved_id =
        session_id.or_else(|| path.file_stem().map(|s| s.to_string_lossy().to_string()))?;

    Some(SessionDetail {
        agent: crate::agents::Agent::Claude.id().to_string(),
        id: resolved_id,
        project_name: cwd.as_deref().and_then(|p| {
            Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
        }),
        project_path: cwd,
        branch,
        model,
        start_ts: start_ts.unwrap_or(0),
        end_ts: end_ts.unwrap_or(0),
        message_count: messages,
        cost_usd: cost,
        subagent_count: subagents.len() as u32,
        subagent_cost_usd: subagent_cost,
        subagents: runs,
        usage,
        first_prompt,
        files_modified,
        events,
    })
}

/// Bumped by every search; a search that sees a newer value stops early, so
/// queries typed in quick succession don't pile up full-disk scans.
static SEARCH_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Case-insensitive full-text search over every transcript's user and
/// assistant text (tool calls and results are skipped). Lines are
/// pre-filtered on the raw JSON before parsing, so a file with no hit costs
/// one scan. Most matches first. A search superseded by a newer one returns
/// whatever it has so far (the caller has already moved on).
pub fn search_transcripts(query: &str) -> Vec<TranscriptMatch> {
    use std::sync::atomic::Ordering;
    let generation = SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let needle = query.trim().to_lowercase();
    if needle.chars().count() < 2 {
        return Vec::new();
    }
    let Some(root) = projects_dir() else {
        return Vec::new();
    };
    let Ok(projects) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for project in projects.flatten() {
        let Ok(files) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for file in files.flatten() {
            let p = file.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if SEARCH_GENERATION.load(Ordering::SeqCst) != generation {
                return out;
            }
            let matches = count_transcript_matches(&p, &needle);
            if matches == 0 {
                continue;
            }
            if let Some(stem) = p.file_stem() {
                out.push(TranscriptMatch {
                    session_id: stem.to_string_lossy().to_string(),
                    matches,
                });
            }
        }
    }
    out.sort_by(|a, b| b.matches.cmp(&a.matches));
    out
}

fn count_transcript_matches(path: &Path, needle: &str) -> u32 {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    // Quotes and backslashes are escaped in the raw JSON, so the prefilter
    // would miss them — parse every line in that case.
    let prefilter = !needle.contains('"') && !needle.contains('\\');
    let mut n = 0u32;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if prefilter && !contains_ignore_case(&line, needle) {
            continue;
        }
        let Ok(value): Result<serde_json::Value, _> = serde_json::from_str(&line) else {
            continue;
        };
        let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if kind != "user" && kind != "assistant" {
            continue;
        }
        let count = |t: &str| t.to_lowercase().matches(needle).count() as u32;
        match value.get("message").and_then(|m| m.get("content")) {
            Some(serde_json::Value::String(s)) => n += count(s),
            Some(serde_json::Value::Array(parts)) => {
                for part in parts {
                    if part.get("type").and_then(|t| t.as_str()) == Some("text") {
                        if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                            n += count(t);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    n
}

/// `haystack.to_lowercase().contains(needle)` for an already-lowercased
/// needle, without allocating when the needle is ASCII (the common case).
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if !needle.is_ascii() {
        return haystack.to_lowercase().contains(needle);
    }
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn extract_text(content: Option<&serde_json::Value>) -> Option<String> {
    let content = content?;
    match content {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        serde_json::Value::Array(parts) => {
            for p in parts {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    if let Some(text) = p.get("text").and_then(|t| t.as_str()) {
                        let t = text.trim();
                        if !t.is_empty() {
                            return Some(t.to_string());
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_tool_result(block: &serde_json::Value) -> Option<String> {
    let content = block.get("content")?;
    let raw = match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => {
            let mut buf = String::new();
            for p in parts {
                if let Some(text) = p.get("text").and_then(|t| t.as_str()) {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(text);
                }
            }
            buf
        }
        _ => return None,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_chars(trimmed, TOOL_RESULT_TRUNCATE))
    }
}

fn summarize_tool(tool: &str, input: &serde_json::Value) -> String {
    match tool {
        "Read" | "Edit" | "Write" | "NotebookEdit" => input
            .get("file_path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "Bash" => {
            let cmd = input.get("command").and_then(|v| v.as_str()).unwrap_or("");
            truncate_chars(cmd, 200)
        }
        "Glob" | "Grep" => {
            let pattern = input.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            let path = input.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match (pattern.is_empty(), path.is_empty()) {
                (false, false) => format!("{pattern} in {path}"),
                (false, true) => pattern.to_string(),
                (true, false) => path.to_string(),
                (true, true) => String::new(),
            }
        }
        "Task" | "Agent" => input
            .get("description")
            .or_else(|| input.get("subagent_type"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "Skill" => input
            .get("skill")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "WebFetch" | "WebSearch" => input
            .get("url")
            .or_else(|| input.get("query"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => input
            .as_object()
            .and_then(|o| o.values().find_map(|v| v.as_str()))
            .map(|s| truncate_chars(s, 200))
            .unwrap_or_default(),
    }
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let truncated: String = s.chars().take(n).collect();
    format!("{truncated}…")
}

/// Walks ~/.claude/projects/* and returns every session, using the cache
/// to skip files whose mtime is unchanged since last call.
pub fn scan_all(cache: &Cache) -> Result<Vec<Session>> {
    let Some(root) = projects_dir() else {
        return Ok(Vec::new());
    };
    if !root.is_dir() {
        return Ok(Vec::new());
    }

    // Collect (path, stamp, subagent files) for every session .jsonl
    let mut current: Vec<(PathBuf, Stamp, Vec<PathBuf>)> = Vec::new();
    for project_entry in std::fs::read_dir(&root)?.flatten() {
        let project_path = project_entry.path();
        if !project_path.is_dir() {
            continue;
        }
        for file_entry in std::fs::read_dir(&project_path)?.flatten() {
            let p = file_entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let mtime = file_entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let subagents = subagent_files(&p);
            let newest = subagents
                .iter()
                .filter_map(|s| s.metadata().and_then(|m| m.modified()).ok())
                .fold(mtime, SystemTime::max);
            current.push((p, (newest, subagents.len()), subagents));
        }
    }

    // Held for the whole scan: concurrent first-load queries (dashboard,
    // costs, sessions, stats) queue behind one parse instead of each
    // re-parsing every transcript in parallel.
    let mut state = cache.inner.lock().unwrap();
    if !state.hydrated {
        state.entries = read_disk_cache();
        state.hydrated = true;
    }
    let entries = &mut state.entries;

    // Evict files no longer present
    let before = entries.len();
    let live: std::collections::HashSet<&PathBuf> = current.iter().map(|(p, _, _)| p).collect();
    entries.retain(|p, _| live.contains(p));
    let evicted = entries.len() != before;

    let stale: Vec<&(PathBuf, Stamp, Vec<PathBuf>)> = current
        .iter()
        .filter(|(path, stamp, _)| entries.get(path).is_none_or(|e| e.stamp != *stamp))
        .collect();
    let parsed: Vec<(PathBuf, CacheEntry)> = stale
        .par_iter()
        .map(|(path, stamp, subagents)| {
            let session = parse_session_file(path, subagents);
            (path.clone(), CacheEntry { stamp: *stamp, session })
        })
        .collect();
    let changed = evicted || !parsed.is_empty();
    entries.extend(parsed);
    if changed {
        write_disk_cache(entries);
    }

    let mut sessions: Vec<Session> = current
        .iter()
        .filter_map(|(path, _, _)| entries.get(path)?.session.clone())
        .collect();

    sessions.sort_by(|a, b| b.end_ts.cmp(&a.end_ts));
    Ok(sessions)
}

/// Aggregate stats for the Sessions view.
pub fn stats(sessions: &[Session]) -> SessionStats {
    let mut hour_histogram = [0u32; 24];
    let mut by_model: HashMap<(String, String), ModelUsage> = HashMap::new();
    let mut total_messages = 0u64;
    let mut total_cost = 0.0;
    let mut usage = TokenUsage::default();

    let day_buckets = day_buckets(sessions, 84, |_| 1.0);

    for s in sessions {
        total_messages += s.message_count as u64;
        total_cost += s.cost_usd;
        usage.input += s.usage.input;
        usage.output += s.usage.output;
        usage.cache_read += s.usage.cache_read;
        usage.cache_creation += s.usage.cache_creation;
        usage.cache_creation_1h += s.usage.cache_creation_1h;

        if let Some(dt) = millis_to_utc(s.start_ts) {
            let hour = dt.hour() as usize;
            hour_histogram[hour] = hour_histogram[hour].saturating_add(1);
        }

        let key = s.model.clone().unwrap_or_else(|| "unknown".into());
        let entry = by_model.entry((s.agent.clone(), key.clone())).or_insert(ModelUsage {
            model: key,
            agent: s.agent.clone(),
            sessions: 0,
            cost_usd: 0.0,
            tokens: 0,
            cache_read_tokens: 0,
            cache_read_savings_usd: 0.0,
        });
        entry.sessions += 1;
        entry.cost_usd += s.cost_usd;
        entry.tokens += s.usage.input + s.usage.output;
        entry.cache_read_tokens += s.usage.cache_read;
        // Anthropic's discounted cache-read rates; other agents bill their own way.
        if s.agent == crate::agents::Agent::Claude.id() {
            entry.cache_read_savings_usd +=
                crate::pricing::cache_read_savings_usd(&entry.model, s.usage.cache_read);
        }
    }

    let mut by_model: Vec<ModelUsage> = by_model.into_values().collect();
    by_model.sort_by(|a, b| b.tokens.cmp(&a.tokens));

    let total_tokens = usage.input + usage.output;

    SessionStats {
        total_sessions: sessions.len(),
        total_messages,
        total_cost_usd: total_cost,
        total_tokens,
        usage,
        hour_histogram,
        day_histogram: day_buckets.iter().map(|v| *v as u32).collect(),
        by_model,
    }
}

/// Cost breakdown for the Costs view.
pub fn costs(sessions: &[Session]) -> CostBreakdown {
    let mut by_model: HashMap<(String, String), ModelUsage> = HashMap::new();
    let mut by_repo: HashMap<String, RepoCost> = HashMap::new();
    let mut total = 0.0_f64;
    let mut total_tokens: u64 = 0;
    let mut total_messages: u64 = 0;
    let mut subagent_usd = 0.0_f64;

    for s in sessions {
        total += s.cost_usd;
        subagent_usd += s.subagent_cost_usd;
        let session_tokens = s.usage.input + s.usage.output;
        total_tokens += session_tokens;
        total_messages += s.message_count as u64;
        let model_key = s.model.clone().unwrap_or_else(|| "unknown".into());
        let m = by_model.entry((s.agent.clone(), model_key.clone())).or_insert(ModelUsage {
            model: model_key,
            agent: s.agent.clone(),
            sessions: 0,
            cost_usd: 0.0,
            tokens: 0,
            cache_read_tokens: 0,
            cache_read_savings_usd: 0.0,
        });
        m.sessions += 1;
        m.cost_usd += s.cost_usd;
        m.tokens += session_tokens;
        m.cache_read_tokens += s.usage.cache_read;
        // Anthropic's discounted cache-read rates; other agents bill their own way.
        if s.agent == crate::agents::Agent::Claude.id() {
            m.cache_read_savings_usd +=
                crate::pricing::cache_read_savings_usd(&m.model, s.usage.cache_read);
        }

        let repo_key = s
            .project_name
            .clone()
            .or_else(|| s.project_path.clone())
            .unwrap_or_else(|| "(unknown)".into());
        let r = by_repo.entry(repo_key.clone()).or_insert(RepoCost {
            repo_name: repo_key,
            repo_path: s.project_path.clone(),
            cost_usd: 0.0,
            sessions: 0,
            tokens: 0,
            messages: 0,
            hosts: Vec::new(),
            on_this_machine: false,
        });
        r.cost_usd += s.cost_usd;
        r.sessions += 1;
        r.tokens += session_tokens;
        r.messages += s.message_count as u64;
        match &s.host {
            Some(h) if !r.hosts.contains(h) => r.hosts.push(h.clone()),
            Some(_) => {}
            None => r.on_this_machine = true,
        }
    }
    for r in by_repo.values_mut() {
        r.hosts.sort();
    }

    let mut by_model: Vec<ModelUsage> = by_model.into_values().collect();
    by_model.sort_by(|a, b| b.cost_usd.partial_cmp(&a.cost_usd).unwrap());
    let mut by_repo: Vec<RepoCost> = by_repo.into_values().collect();
    by_repo.sort_by(|a, b| b.cost_usd.partial_cmp(&a.cost_usd).unwrap());

    let by_day = cost_day_buckets(sessions, COST_DAYS);

    CostBreakdown {
        total_usd: total,
        subagent_usd,
        total_tokens,
        total_messages,
        by_model,
        by_repo,
        by_day,
    }
}

/// One session's spend in one 15-minute slot, for `repo_cost_detail`.
struct Spend {
    ts: i64,
    /// Index of the session, so a bucket counts it once.
    session: usize,
    messages: u64,
    tokens: u64,
    cost_usd: f64,
}

/// Adds spend to buckets, counting each session once per bucket.
#[derive(Default)]
struct BucketFill(HashSet<(i64, usize)>);

impl BucketFill {
    fn add(&mut self, b: &mut CostBucket, e: &Spend) {
        if self.0.insert((b.start_ts, e.session)) {
            b.sessions += 1;
        }
        b.messages += e.messages;
        b.tokens += e.tokens;
        b.cost_usd += e.cost_usd;
    }
}

/// Per-repo cost detail for the trailing 30 days. Buckets are computed in
/// the user's local timezone for day/week alignment, since the UI labels
/// them with calendar dates — but ts ranges stay in UTC millis so the
/// frontend doesn't need to second-guess the math.
pub fn repo_cost_detail(sessions: &[Session], repo_key: &str) -> RepoCostDetail {
    // Filter to this repo, by the same key the by_repo aggregation uses:
    // project_name → project_path → "(unknown)".
    let matching: Vec<&Session> = sessions
        .iter()
        .filter(|s| {
            let key = s
                .project_name
                .clone()
                .or_else(|| s.project_path.clone())
                .unwrap_or_else(|| "(unknown)".into());
            key == repo_key
        })
        .collect();

    // Cap the detail window to the trailing 30 days for symmetry with the
    // main Costs view's byDay window.
    let today_local = Local::now().date_naive();
    let cutoff_local = today_local - ChronoDuration::days(29);
    let in_window = |ts: i64| {
        millis_to_local_date(ts).is_some_and(|d| d >= cutoff_local && d <= today_local)
    };

    // Spend lands when it happened, like the main view's byDay: a session
    // resumed today bills today, whenever it started. Messages and tokens
    // aren't recorded per slot, so they go with the session's first entry.
    let mut spend: Vec<Spend> = Vec::new();
    for (session, s) in matching.iter().enumerate() {
        let from = spend.len();
        for (&ts, &cost_usd) in s.cost_by_slot.iter().filter(|(&ts, _)| in_window(ts)) {
            spend.push(Spend { ts, session, messages: 0, tokens: 0, cost_usd });
        }
        if spend.len() == from && in_window(s.start_ts) {
            spend.push(Spend { ts: s.start_ts, session, messages: 0, tokens: 0, cost_usd: 0.0 });
        }
        if let Some(first) = spend.get_mut(from) {
            first.messages = s.message_count as u64;
            first.tokens = s.usage.input + s.usage.output;
        }
    }
    spend.sort_by_key(|e| e.ts);

    // Totals across the rolling 30 day window.
    let totals = CostTotals {
        sessions: spend.iter().map(|e| e.session).collect::<HashSet<_>>().len() as u32,
        messages: spend.iter().map(|e| e.messages).sum(),
        tokens: spend.iter().map(|e| e.tokens).sum(),
        cost_usd: spend.iter().map(|e| e.cost_usd).sum(),
    };

    let by_day = bucket_by_day(&spend, cutoff_local, today_local);
    let by_five_hour = bucket_by_five_hour(&spend);
    let by_week = bucket_by_week(&spend, cutoff_local, today_local);
    let by_weekly_session = bucket_by_weekly_session(&spend);

    // Repo metadata: take the first session that has both fields.
    let repo_name = matching
        .iter()
        .find_map(|s| s.project_name.clone())
        .unwrap_or_else(|| repo_key.to_string());
    let repo_path = matching.iter().find_map(|s| s.project_path.clone());

    RepoCostDetail {
        repo_name,
        repo_path,
        totals,
        by_day,
        by_five_hour,
        by_week,
        by_weekly_session,
    }
}

/// Bill `cost` at `ts` to its local day and its 15-minute UTC slot.
fn add_day_spend(days: &mut BTreeMap<NaiveDate, f64>, slots: &mut SlotSpend, ts: i64, cost: f64) {
    if let Some(day) = millis_to_local_date(ts) {
        *days.entry(day).or_insert(0.0) += cost;
    }
    *slots.entry(ts.div_euclid(SPEND_SLOT_MS) * SPEND_SLOT_MS).or_insert(0.0) += cost;
}

/// Local-day totals rebuilt from UTC slots, for spend recorded on a machine
/// in another time zone. A slot's start decides its day.
pub fn days_from_slots(slots: &SlotSpend) -> BTreeMap<NaiveDate, f64> {
    let mut days = BTreeMap::new();
    for (&start, &cost) in slots {
        if let Some(day) = millis_to_local_date(start) {
            *days.entry(day).or_insert(0.0) += cost;
        }
    }
    days
}

fn millis_to_local_date(ms: i64) -> Option<NaiveDate> {
    let dt = millis_to_utc(ms)?;
    Some(dt.with_timezone(&Local).date_naive())
}

/// Daily buckets between cutoff..=today inclusive, oldest → newest. Empty
/// days are included so the UI can paint a continuous strip.
fn bucket_by_day(spend: &[Spend], cutoff: NaiveDate, today: NaiveDate) -> Vec<CostBucket> {
    let span = (today - cutoff).num_days() + 1;
    let mut out: Vec<CostBucket> = Vec::with_capacity(span as usize);
    for i in 0..span {
        let date = cutoff + ChronoDuration::days(i);
        let label = date.format("%a, %b %-d").to_string();
        let start_ts = date
            .and_hms_opt(0, 0, 0)
            .and_then(|ndt| ndt.and_local_timezone(Local).single())
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(0);
        let end_ts = (date + ChronoDuration::days(1))
            .and_hms_opt(0, 0, 0)
            .and_then(|ndt| ndt.and_local_timezone(Local).single())
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(0);
        out.push(CostBucket {
            start_ts,
            end_ts,
            label,
            sessions: 0,
            messages: 0,
            tokens: 0,
            cost_usd: 0.0,
        });
    }

    let mut fill = BucketFill::default();
    for e in spend {
        let Some(date) = millis_to_local_date(e.ts) else {
            continue;
        };
        let diff = (date - cutoff).num_days();
        if let Some(b) = out.get_mut(diff as usize) {
            fill.add(b, e);
        }
    }
    out
}

const FIVE_HOUR_MS: i64 = 5 * 60 * 60 * 1000;

/// Anthropic-style 5h windows aligned to floor(ts / 5h). Only windows with
/// activity are emitted, newest → oldest (the UI typically wants "latest
/// 5h windows" at the top).
fn bucket_by_five_hour(spend: &[Spend]) -> Vec<CostBucket> {
    let mut buckets: BTreeMap<i64, CostBucket> = BTreeMap::new();
    let mut fill = BucketFill::default();
    for e in spend {
        let start = (e.ts / FIVE_HOUR_MS) * FIVE_HOUR_MS;
        let end = start + FIVE_HOUR_MS;
        let entry = buckets.entry(start).or_insert_with(|| CostBucket {
            start_ts: start,
            end_ts: end,
            label: format_window_label(start, end),
            sessions: 0,
            messages: 0,
            tokens: 0,
            cost_usd: 0.0,
        });
        fill.add(entry, e);
    }
    // BTreeMap iterates ascending; reverse for newest-first.
    buckets.into_values().rev().collect()
}

fn format_window_label(start_ms: i64, end_ms: i64) -> String {
    let Some(start) = millis_to_utc(start_ms) else {
        return String::new();
    };
    let Some(end) = millis_to_utc(end_ms) else {
        return String::new();
    };
    let start_local = start.with_timezone(&Local);
    let end_local = end.with_timezone(&Local);
    let same_day = start_local.date_naive() == end_local.date_naive();
    if same_day {
        format!(
            "{} · {}–{}",
            start_local.format("%a, %b %-d"),
            start_local.format("%-I%P"),
            end_local.format("%-I%P"),
        )
    } else {
        format!(
            "{} {} – {} {}",
            start_local.format("%b %-d"),
            start_local.format("%-I%P"),
            end_local.format("%b %-d"),
            end_local.format("%-I%P"),
        )
    }
}

/// Calendar-week buckets (Mon → Sun) spanning cutoff..=today.
fn bucket_by_week(spend: &[Spend], cutoff: NaiveDate, today: NaiveDate) -> Vec<CostBucket> {
    // Roll back to the Monday of the earliest covered week.
    let first_monday =
        cutoff - ChronoDuration::days(cutoff.weekday().num_days_from_monday() as i64);
    let mut weeks: Vec<NaiveDate> = Vec::new();
    let mut cursor = first_monday;
    while cursor <= today {
        weeks.push(cursor);
        cursor += ChronoDuration::days(7);
    }

    let mut out: Vec<CostBucket> = weeks
        .iter()
        .map(|monday| {
            let sunday = *monday + ChronoDuration::days(6);
            let start_ts = monday
                .and_hms_opt(0, 0, 0)
                .and_then(|ndt| ndt.and_local_timezone(Local).single())
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0);
            let end_ts = (*monday + ChronoDuration::days(7))
                .and_hms_opt(0, 0, 0)
                .and_then(|ndt| ndt.and_local_timezone(Local).single())
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0);
            let label = format!("{} – {}", monday.format("%b %-d"), sunday.format("%b %-d"),);
            CostBucket {
                start_ts,
                end_ts,
                label,
                sessions: 0,
                messages: 0,
                tokens: 0,
                cost_usd: 0.0,
            }
        })
        .collect();

    let mut fill = BucketFill::default();
    for e in spend {
        let Some(date) = millis_to_local_date(e.ts) else {
            continue;
        };
        let monday = date - ChronoDuration::days(date.weekday().num_days_from_monday() as i64);
        if let Some(b) = out.iter_mut().find(|b| {
            millis_to_local_date(b.start_ts)
                .map(|d| d == monday)
                .unwrap_or(false)
        }) {
            fill.add(b, e);
        }
    }
    // Newest week first.
    out.reverse();
    out
}

const WEEKLY_SESSION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Anthropic-style 7-day rolling sessions. Walk spend in time order (`spend`
/// is sorted); each block starts at the first spend after the previous block ended,
/// and runs for 7 days from that start.
fn bucket_by_weekly_session(spend: &[Spend]) -> Vec<CostBucket> {
    let mut out: Vec<CostBucket> = Vec::new();
    let mut block_end: i64 = i64::MIN;
    let mut fill = BucketFill::default();
    for e in spend {
        if e.ts >= block_end {
            let start = e.ts;
            let end = start + WEEKLY_SESSION_MS;
            out.push(CostBucket {
                start_ts: start,
                end_ts: end,
                label: format_window_label(start, end),
                sessions: 0,
                messages: 0,
                tokens: 0,
                cost_usd: 0.0,
            });
            block_end = end;
        }
        let bucket = out.last_mut().expect("just pushed");
        fill.add(bucket, e);
    }
    out.reverse();
    out
}

/// Rolling-window day buckets of cost in USD (oldest → newest), summed from
/// each session's per-message daily attribution (`Session::cost_by_day`).
///
/// Unlike `day_buckets`, which keys off a single `start_ts`, this spreads a
/// session's spend across every local calendar day it was actually active on.
/// That's what keeps the "Today" / 30-day cost figures consistent with the
/// per-message 5h/weekly windows in `scanners::usage` — a session resumed days
/// after it started (Claude Code reuses the original JSONL, so `start_ts` stays
/// pinned to day one) no longer dumps all of its recent cost on the wrong day.
pub fn cost_day_buckets(sessions: &[Session], days: usize) -> Vec<f64> {
    let today = Local::now().date_naive();
    let mut out = vec![0.0; days];
    let span = days as i64;
    for s in sessions {
        for (date, cost) in &s.cost_by_day {
            let diff = today.signed_duration_since(*date).num_days();
            if (0..span).contains(&diff) {
                let idx = (span - 1 - diff) as usize;
                out[idx] += cost;
            }
        }
    }
    out
}

/// Days in `CostBreakdown::by_day`: enough to reach the 1st from the 31st, so
/// month-to-date sums are whole. Readers wanting 30 days take the last 30.
pub const COST_DAYS: usize = 31;

/// Rolling-window day buckets (oldest → newest), keyed off session start_ts.
/// Days are bucketed in the user's local timezone so "Today" / "This week"
/// reflect calendar days as the user experiences them, not UTC.
fn day_buckets(sessions: &[Session], days: usize, value_fn: impl Fn(&Session) -> f64) -> Vec<f64> {
    let today = Local::now().date_naive();
    let mut out = vec![0.0; days];
    let span = days as i64;
    for s in sessions {
        let Some(dt) = millis_to_utc(s.start_ts) else {
            continue;
        };
        let local_date = dt.with_timezone(&Local).date_naive();
        let diff = today.signed_duration_since(local_date).num_days();
        if (0..span).contains(&diff) {
            let idx = (span - 1 - diff) as usize;
            out[idx] += value_fn(s);
        }
    }
    out
}

fn millis_to_utc(ms: i64) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(ms)
}

/// 30d session-count histogram for the Dashboard.
pub fn activity_30d(sessions: &[Session]) -> Vec<u32> {
    day_buckets(sessions, 30, |_| 1.0)
        .iter()
        .map(|v| *v as u32)
        .collect()
}

/// Tool usage stats for the Tools view. Aggregates the new richer fields on
/// each session into the rolling-window metrics + top-N lists the UI needs.
pub fn tool_stats(sessions: &[Session]) -> ToolStats {
    let mut by_tool: HashMap<String, ToolBreakdown> = HashMap::new();
    let mut total_calls = 0u64;
    let mut total_errors = 0u64;
    let mut sequences: HashMap<String, u32> = HashMap::new();
    let mut error_by_name: HashMap<String, u32> = HashMap::new();
    let mut files: HashMap<String, (u32, Option<String>)> = HashMap::new();
    let mut commands: HashMap<String, u32> = HashMap::new();
    let mut projects: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut by_day_map: BTreeMap<String, u32> = BTreeMap::new();

    let today = Local::now().date_naive();
    let cutoff_365 = today - chrono::Duration::days(364);
    let cutoff_7 = today - chrono::Duration::days(6);
    let cutoff_14 = today - chrono::Duration::days(13);
    let mut last_7d_calls = 0u64;
    let mut prior_7d_calls = 0u64;

    for s in sessions {
        total_errors += s.tool_errors as u64;
        for (name, count) in &s.tool_uses {
            total_calls += *count as u64;
            let entry = by_tool.entry(name.clone()).or_insert(ToolBreakdown {
                name: name.clone(),
                calls: 0,
                errors: 0,
            });
            entry.calls += *count as u64;
        }
        for (name, errs) in &s.tool_errors_by_name {
            *error_by_name.entry(name.clone()).or_insert(0) += *errs;
        }
        for (key, count) in &s.tool_sequences {
            *sequences.entry(key.clone()).or_insert(0) += *count;
        }
        for (path, count) in &s.files_edited {
            let entry = files
                .entry(path.clone())
                .or_insert((0, s.project_name.clone()));
            entry.0 += *count;
            // Prefer a non-None repo if seen later.
            if entry.1.is_none() && s.project_name.is_some() {
                entry.1 = s.project_name.clone();
            }
        }
        for (cmd, count) in &s.bash_commands {
            *commands.entry(cmd.clone()).or_insert(0) += *count;
        }
        if let Some(name) = s.project_name.clone() {
            projects.insert(name);
        }

        // Day bucketing + last/prior week counts.
        let session_calls: u32 = s.tool_uses.values().sum();
        if session_calls == 0 {
            continue;
        }
        let Some(dt) = millis_to_utc(s.start_ts) else {
            continue;
        };
        let date = dt.with_timezone(&Local).date_naive();
        if date >= cutoff_365 && date <= today {
            let key = date.format("%Y-%m-%d").to_string();
            *by_day_map.entry(key).or_insert(0) += session_calls;
        }
        if date >= cutoff_7 && date <= today {
            last_7d_calls += session_calls as u64;
        } else if date >= cutoff_14 && date < cutoff_7 {
            prior_7d_calls += session_calls as u64;
        }
    }

    // Project this tool's error count back into the by_tool list so the UI
    // can show inline error counts on each row.
    let mut by_tool_vec: Vec<ToolBreakdown> = by_tool.into_values().collect();
    for t in &mut by_tool_vec {
        if let Some(errs) = error_by_name.get(&t.name) {
            t.errors = *errs as u64;
        }
    }
    by_tool_vec.sort_by(|a, b| b.calls.cmp(&a.calls));
    let top_tools: Vec<ToolBreakdown> = by_tool_vec.iter().take(10).cloned().collect();

    // Top consecutive sequences.
    let mut seq_vec: Vec<(String, u32)> = sequences.into_iter().collect();
    seq_vec.sort_by(|a, b| b.1.cmp(&a.1));
    let sequences_out: Vec<SequenceEntry> = seq_vec
        .into_iter()
        .take(10)
        .filter_map(|(key, count)| {
            let mut parts = key.split('\u{2192}');
            let from = parts.next()?.to_string();
            let to = parts.next()?.to_string();
            Some(SequenceEntry { from, to, count })
        })
        .collect();

    // Error-prone tools: error count + percentage of that tool's total calls.
    let mut error_prone: Vec<ErrorEntry> = error_by_name
        .iter()
        .filter_map(|(tool, errs)| {
            let calls = by_tool_vec.iter().find(|t| &t.name == tool)?.calls;
            let pct = if calls > 0 {
                ((*errs as f64 / calls as f64) * 100.0).round() as u32
            } else {
                0
            };
            Some(ErrorEntry {
                tool: tool.clone(),
                errors: *errs,
                error_pct: pct,
            })
        })
        .collect();
    error_prone.sort_by(|a, b| b.errors.cmp(&a.errors));
    error_prone.truncate(10);

    let mut top_files: Vec<FileEntry> = files
        .into_iter()
        .map(|(path, (count, repo))| FileEntry { path, repo, count })
        .collect();
    top_files.sort_by(|a, b| b.count.cmp(&a.count));
    let total_files_touched = top_files.len() as u64;
    top_files.truncate(10);

    let mut top_commands: Vec<CommandEntry> = commands
        .into_iter()
        .map(|(command, count)| CommandEntry { command, count })
        .collect();
    top_commands.sort_by(|a, b| b.count.cmp(&a.count));
    top_commands.truncate(10);

    // Build full 365-day series, oldest → newest, filling zero days.
    let mut by_day = Vec::with_capacity(365);
    for i in 0..365 {
        let d = cutoff_365 + chrono::Duration::days(i as i64);
        let key = d.format("%Y-%m-%d").to_string();
        let calls = by_day_map.get(&key).copied().unwrap_or(0);
        by_day.push(DayBucket { date: key, calls });
    }

    let session_count = sessions.len().max(1);
    let avg_calls_per_session = total_calls as f64 / session_count as f64;
    let error_rate_pct = if total_calls > 0 {
        (total_errors as f64 / total_calls as f64) * 100.0
    } else {
        0.0
    };
    let vs_last_week_pct = if prior_7d_calls > 0 {
        ((last_7d_calls as f64 - prior_7d_calls as f64) / prior_7d_calls as f64) * 100.0
    } else {
        0.0
    };

    ToolStats {
        total_calls,
        total_errors,
        total_files_touched,
        avg_calls_per_session,
        error_rate_pct,
        vs_last_week_pct,
        projects: projects.into_iter().collect(),
        by_day,
        by_tool: top_tools,
        sequences: sequences_out,
        error_prone,
        top_files,
        top_commands,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant_line(ts: &str, model: &str, input: u64, output: u64) -> String {
        serde_json::json!({
            "type": "assistant",
            "timestamp": ts,
            "sessionId": "parent",
            "message": {
                "model": model,
                "usage": { "input_tokens": input, "output_tokens": output }
            }
        })
        .to_string()
    }

    /// Claude Code splits one API response into a line per content block,
    /// each carrying the full usage. The main transcript and a subagent's
    /// both bill such a response once; a new message id is a new call.
    #[test]
    fn repeated_content_block_lines_bill_once() {
        let line = |id: &str, req: &str, block: &str| {
            serde_json::json!({
                "type": "assistant",
                "timestamp": "2026-10-20T12:00:00.000Z",
                "requestId": req,
                "message": {
                    "id": id,
                    "model": "claude-sonnet-5-5",
                    "content": [{ "type": block }],
                    "usage": { "input_tokens": 1_000, "output_tokens": 100 }
                }
            })
            .to_string()
        };
        let lines = [
            line("msg_1", "req_1", "thinking"),
            line("msg_1", "req_1", "text"),
            line("msg_1", "req_1", "tool_use"),
            line("msg_2", "req_2", "text"),
        ]
        .join("\n");
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("parent.jsonl");
        let sub = dir.path().join("agent-x.jsonl");
        std::fs::write(&main, &lines).unwrap();
        std::fs::write(&sub, &lines).unwrap();

        let alone = parse_session_file(&main, &[]).unwrap();
        assert_eq!(alone.usage.input, 2_000);
        assert_eq!(alone.usage.output, 200);
        let rolled = parse_session_file(&main, &[sub]).unwrap();
        assert_eq!(rolled.usage.input, 4_000);
        assert!((rolled.subagent_cost_usd - alone.cost_usd).abs() < 1e-9);
    }

    #[test]
    fn subagent_run_reads_meta_and_prefers_transcript_model() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("agent-abc.jsonl");
        let lines = [
            r#"{"type":"user","timestamp":"2026-11-18T10:00:00Z","message":{"content":"go"}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-18T10:02:00Z","message":{"model":"claude-sonnet-5-5","content":[{"type":"tool_use","name":"Read","input":{}},{"type":"tool_use","name":"Grep","input":{}}]}}"#,
        ];
        std::fs::write(&t, lines.join("\n")).unwrap();
        std::fs::write(
            dir.path().join("agent-abc.meta.json"),
            r#"{"agentType":"code-reviewer","description":"Review","pickedEffortModel":"claude-fable-5-1"}"#,
        )
        .unwrap();
        let run = subagent_run(&t, 0.5);
        assert_eq!(run.id, "abc");
        assert_eq!(run.agent_type.as_deref(), Some("code-reviewer"));
        assert_eq!(run.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(run.tool_calls, 2);
        assert_eq!(run.end_ts - run.started_ts, 120_000);
        // Just written and no marker: still running.
        assert!(!run.finished);

        // Quiet past the live window with no marker: the run was abandoned.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&t).unwrap().set_modified(old).unwrap();
        assert!(subagent_run(&t, 0.5).finished);
    }

    /// Spend lands on the branch each turn ran on, and subagent turns without
    /// a `gitBranch` fall back to the parent's current branch.
    #[test]
    fn cost_splits_by_git_branch() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("s.jsonl");
        let line = |branch: &str| {
            let mut v: serde_json::Value =
                serde_json::from_str(&assistant_line("2026-10-20T12:00:00.000Z", "claude-sonnet-5-5", 1_000, 100)).unwrap();
            v["gitBranch"] = branch.into();
            v.to_string()
        };
        std::fs::write(&main, [line("main"), line("fix/login"), line("HEAD")].join("\n")).unwrap();
        let sub = dir.path().join("agent-x.jsonl");
        std::fs::write(&sub, assistant_line("2026-10-20T12:01:00.000Z", "claude-sonnet-5-5", 1_000, 100)).unwrap();

        let s = parse_session_file(&main, &[sub]).unwrap();
        let total = |b: &str| s.cost_by_branch[b].values().sum::<f64>();
        let one = total("main");
        assert!(one > 0.0);
        assert_eq!(s.branch.as_deref(), Some("main"));
        // "fix/login" turn, plus the subagent turn (falls back to "HEAD" → dropped).
        assert!((total("fix/login") - one).abs() < 1e-9);
        assert!(!s.cost_by_branch.contains_key("HEAD"));
        // Spend is keyed by the minute the turn ran.
        let noon = parse_iso_ts("2026-10-20T12:00:00.000Z").unwrap();
        assert_eq!(s.cost_by_branch["main"].keys().copied().collect::<Vec<_>>(), [noon]);
    }

    /// Subagent transcripts live in `<session-id>/subagents/` and their spend
    /// must land on the parent session — tokens, cost and day buckets — while
    /// message and tool counts stay main-thread.
    #[test]
    fn subagent_spend_rolls_into_parent_session() {
        let dir = std::env::temp_dir().join(format!("lunopeak-subagents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub_dir = dir.join("parent").join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let main = dir.join("parent.jsonl");
        let ts = "2026-10-20T12:00:00.000Z";
        std::fs::write(&main, assistant_line(ts, "claude-sonnet-5-5", 1_000, 100)).unwrap();
        std::fs::write(
            sub_dir.join("agent-a1.jsonl"),
            [
                serde_json::json!({ "type": "user", "isSidechain": true, "timestamp": ts }).to_string(),
                assistant_line(ts, "claude-sonnet-5-5", 2_000, 200),
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(sub_dir.join("agent-a1.meta.json"), "{}").unwrap();

        // A Workflow's agents sit one level deeper, beside its journal.
        let wf_dir = sub_dir.join("workflows").join("wf_1");
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::write(wf_dir.join("agent-w1.jsonl"), assistant_line(ts, "claude-sonnet-5-5", 4_000, 400)).unwrap();
        std::fs::write(wf_dir.join("journal.jsonl"), r#"{"type":"launched"}"#).unwrap();

        let subs = subagent_files(&main);
        assert_eq!(subs.len(), 2, "meta.json and journal.jsonl must be ignored");

        let alone = parse_session_file(&main, &[]).unwrap();
        let rolled = parse_session_file(&main, &subs).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(rolled.usage.input, 7_000);
        assert_eq!(rolled.usage.output, 700);
        assert_eq!(rolled.message_count, alone.message_count);
        assert_eq!(rolled.subagent_count, 2);
        assert!(rolled.subagent_cost_usd > 0.0);
        assert!((rolled.cost_usd - alone.cost_usd - rolled.subagent_cost_usd).abs() < 1e-9);
        let day_total: f64 = rolled.cost_by_day.values().sum();
        assert!((day_total - rolled.cost_usd).abs() < 1e-9);
        assert!((costs(&[rolled.clone()]).subagent_usd - rolled.subagent_cost_usd).abs() < 1e-9);
    }

    /// A session whose cost lands on multiple days must spread across those
    /// days — not collapse onto its start date. This is the invariant that
    /// keeps the "Today" cost from being smaller than the per-message 5h
    /// window (which would otherwise show session cost > today cost).
    #[test]
    fn repo_detail_bills_a_resumed_session_when_it_spent() {
        let day_ms = 24 * 60 * 60 * 1000;
        let now = Utc::now().timestamp_millis();
        let slot = |ts: i64| ts.div_euclid(SPEND_SLOT_MS) * SPEND_SLOT_MS;
        let dir = std::env::temp_dir().join(format!("lunopeak-detail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let iso = Utc::now().to_rfc3339();
        std::fs::write(&path, assistant_line(&iso, "claude-sonnet-5-6", 1_000, 100)).unwrap();
        let mut s = parse_session_file(&path, &[]).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        // Started 40 days ago: $5 then, $20 three days ago, $30 now.
        s.project_name = Some("demo".into());
        s.start_ts = now - 40 * day_ms;
        s.message_count = 7;
        s.cost_usd = 55.0;
        s.cost_by_slot = SlotSpend::from([
            (slot(now - 40 * day_ms), 5.0),
            (slot(now - 3 * day_ms), 20.0),
            (slot(now), 30.0),
        ]);

        let d = repo_cost_detail(&[s], "demo");
        assert_eq!((d.totals.sessions, d.totals.messages, d.totals.cost_usd), (1, 7, 50.0));
        assert_eq!(d.by_day.iter().map(|b| b.sessions).sum::<u32>(), 2);
        for buckets in [&d.by_day, &d.by_week, &d.by_five_hour, &d.by_weekly_session] {
            assert_eq!(buckets.iter().map(|b| b.cost_usd).sum::<f64>(), 50.0);
            assert_eq!(buckets.iter().map(|b| b.messages).sum::<u64>(), 7);
        }
        // One 7-day window holds both; the session counts once in it.
        assert_eq!(d.by_weekly_session.len(), 1);
        assert_eq!(d.by_weekly_session[0].sessions, 1);
    }

    #[test]
    fn cost_day_buckets_split_session_across_midnight() {
        let today = Local::now().date_naive();
        let yesterday = today - ChronoDuration::days(1);

        let mut cost_by_day = BTreeMap::new();
        cost_by_day.insert(yesterday, 100.0);
        // On the 31st, this is the 1st.
        cost_by_day.insert(today - ChronoDuration::days(30), 7.0);
        cost_by_day.insert(today, 50.0);

        let session = Session {
            host: None,
            agent: "claude".into(),
            id: "s1".into(),
            project_path: None,
            project_name: None,
            branch: None,
            model: None,
            start_ts: 0,
            end_ts: 0,
            message_count: 0,
            first_prompt: None,
            usage: TokenUsage::default(),
            cost_usd: 150.0,
            cost_by_day,
            cost_by_slot: Default::default(),
            subagent_count: 0,
            subagent_cost_usd: 0.0,
            cost_by_branch: Default::default(),
            tool_uses: BTreeMap::new(),
            tool_errors: 0,
            tool_errors_by_name: BTreeMap::new(),
            tool_sequences: BTreeMap::new(),
            files_edited: BTreeMap::new(),
            bash_commands: BTreeMap::new(),
        };

        let month = costs(std::slice::from_ref(&session)).by_day;
        assert_eq!((month.len(), month[0], month[30]), (31, 7.0, 50.0));

        let buckets = cost_day_buckets(&[session], 30);
        assert_eq!(buckets.len(), 30);
        // Trailing bucket is "today" — only today's spend, not the full session.
        assert_eq!(buckets[29], 50.0);
        assert_eq!(buckets[28], 100.0);
        // No spend leaked anywhere else.
        assert_eq!(buckets[..28].iter().sum::<f64>(), 0.0);
    }
}

