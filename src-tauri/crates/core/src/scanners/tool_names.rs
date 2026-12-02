//! Other agents' tool names → Claude Code's, which the rest of the app
//! already understands: the Live feed's icons, tool stats, and above all
//! `node_wire`'s redaction, which only keeps (and scrubs) summaries of
//! `Bash`, `Read`, `Edit`, `Write`, `Glob`, `Grep`, `WebFetch` and `Skill`.
//! A name not listed here passes through unchanged, so its summary is
//! dropped when shared: the safe default.

pub fn canonical(name: &str) -> String {
    // Case and separators vary by agent: Grok Build writes `Shell` and
    // `StrReplace`, Copilot `str_replace`, Antigravity `run_command`.
    let key: String = name.chars().filter(|c| *c != '_' && *c != '-').collect::<String>().to_ascii_lowercase();
    let mapped = match key.as_str() {
        "bash" | "shell" | "powershell" | "runinterminal" | "runcommand" | "runterminalcmd" => "Bash",
        "view" | "read" | "readfile" | "viewfile" | "viewfileoutline" | "viewcodeitem" => "Read",
        "edit" | "strreplace" | "strreplaceeditor" | "applypatch" | "searchreplace" | "replacefilecontent"
        | "multireplacefilecontent" | "editfile" => "Edit",
        "create" | "write" | "writefile" | "writetofile" => "Write",
        "grep" | "rg" | "grepsearch" => "Grep",
        // A plain-English question, not a pattern: its own name, so node
        // redaction drops it like any free-text summary.
        "codebasesearch" | "semanticsearch" => "CodebaseSearch",
        "glob" | "find" | "listdir" | "findbyname" | "filesearch" => "Glob",
        "webfetch" | "fetch" | "readurlcontent" => "WebFetch",
        "websearch" | "searchweb" => "WebSearch",
        "task" | "invokesubagent" => "Task",
        "skill" => "Skill",
        // Plan / to-do updates (Antigravity's `update_steps`).
        "todowrite" | "updatesteps" | "updatetodo" | "writetodos" => "TodoWrite",
        _ => return name.to_string(),
    };
    mapped.to_string()
}

/// One line describing a tool call, from its arguments, whatever the agent
/// calls them: the path, command, pattern or URL. Empty when none of those.
pub fn summarize(tool: &str, args: &serde_json::Value) -> String {
    let get = |keys: &[&str]| keys.iter().find_map(|k| args.get(*k).and_then(|v| v.as_str())).unwrap_or("");
    let path = || get(&["file_path", "path", "filePath", "Path", "TargetFile", "AbsolutePath", "target_file", "file"]);
    let text = match tool {
        "Read" | "Edit" | "Write" | "NotebookEdit" => path().to_string(),
        "Bash" => get(&["command", "CommandLine", "cmd", "Command"]).to_string(),
        "Glob" | "Grep" => {
            let pattern = get(&["pattern", "Pattern", "glob_pattern", "query", "Query", "regex"]);
            let dir = get(&["path", "SearchPath", "SearchDirectory", "target_directory", "directory", "DirectoryPath"]);
            match (pattern.is_empty(), dir.is_empty()) {
                (false, false) => format!("{pattern} in {dir}"),
                (false, true) => pattern.to_string(),
                (true, _) => dir.to_string(),
            }
        }
        "WebFetch" | "WebSearch" => get(&["url", "Url", "query", "Query"]).to_string(),
        "Task" => get(&["description", "Description", "agent", "name"]).to_string(),
        "Skill" => get(&["skill", "name"]).to_string(),
        _ => args
            .as_object()
            .and_then(|o| o.values().find_map(|v| v.as_str()))
            .unwrap_or("")
            .to_string(),
    };
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 200 {
        format!("{}…", line.chars().take(199).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Tool arguments as an object, whether they arrived as one or as a JSON
/// string.
pub fn args_object(v: Option<&serde_json::Value>) -> serde_json::Value {
    match v {
        Some(serde_json::Value::String(s)) => serde_json::from_str(s).unwrap_or(serde_json::Value::Null),
        Some(v) => v.clone(),
        None => serde_json::Value::Null,
    }
}

/// A transcript reader's view of a session: its `Session` summary plus the
/// events, in the shape Session replay and Transcripts read.
pub fn detail(s: crate::models::Session, events: Vec<crate::models::SessionEvent>) -> crate::models::SessionDetail {
    crate::models::SessionDetail {
        files_modified: s.files_edited.keys().cloned().collect(),
        agent: s.agent,
        id: s.id,
        project_path: s.project_path,
        project_name: s.project_name,
        branch: s.branch,
        model: s.model,
        start_ts: s.start_ts,
        end_ts: s.end_ts,
        message_count: s.message_count,
        cost_usd: s.cost_usd,
        subagent_count: 0,
        subagent_cost_usd: 0.0,
        subagents: Vec::new(),
        usage: s.usage,
        first_prompt: s.first_prompt,
        events,
    }
}

/// A session id that's safe to join onto a folder: one plain path component,
/// as every agent mints them (UUIDs). Ids reach us over IPC.
pub fn safe_id(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && !id.contains(['/', '\\', '\0'])
}

/// A transcript body cut to what replay shows.
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::{canonical, summarize};

    #[test]
    fn codebase_search_is_not_a_pattern() {
        // A question in plain English: not Grep, whose summaries are shared.
        assert_eq!(canonical("codebase_search"), "CodebaseSearch");
        assert_eq!(canonical("grep_search"), "Grep");
    }

    #[test]
    fn summarizes_whatever_the_args_are_called() {
        let v = |j: &str| serde_json::from_str::<serde_json::Value>(j).unwrap();
        assert_eq!(summarize("Bash", &v(r#"{"CommandLine":"npm test\nmore"}"#)), "npm test");
        assert_eq!(summarize("Read", &v(r#"{"TargetFile":"/w/a.ts"}"#)), "/w/a.ts");
        assert_eq!(summarize("Grep", &v(r#"{"Query":"todo","SearchPath":"/w"}"#)), "todo in /w");
        assert_eq!(summarize("github/issue_read", &v(r#"{"issue":"12"}"#)), "12");
        // From real sessions, 2026-12-02: Antigravity's read_file, Grok's Glob.
        assert_eq!(summarize("Read", &v(r#"{"Path":"/w/package.json"}"#)), "/w/package.json");
        assert_eq!(summarize("Glob", &v(r#"{"glob_pattern":"**/*.js","target_directory":"/w"}"#)), "**/*.js in /w");
    }

    #[test]
    fn session_ids_stay_inside_their_folder() {
        assert!(super::safe_id("a56755bc-d14f-4cd1-8927-f5e1af6d54b7"));
        for bad in ["", ".", "..", "../x", "/etc/passwd", "a\\b"] {
            assert!(!super::safe_id(bad), "{bad}");
        }
    }

    #[test]
    fn maps_known_names_and_keeps_the_rest() {
        assert_eq!(canonical("bash"), "Bash");
        assert_eq!(canonical("run_command"), "Bash");
        assert_eq!(canonical("view_file"), "Read");
        assert_eq!(canonical("replace_file_content"), "Edit");
        assert_eq!(canonical("read_url_content"), "WebFetch");
        assert_eq!(canonical("github/issue_read"), "github/issue_read");
        // Grok Build's names, from a real session.
        assert_eq!(canonical("Shell"), "Bash");
        assert_eq!(canonical("StrReplace"), "Edit");
        assert_eq!(canonical("Glob"), "Glob");
        assert_eq!(canonical("update_steps"), "TodoWrite");
        assert_eq!(canonical("mcp__github__list_prs"), "mcp__github__list_prs");
    }
}
