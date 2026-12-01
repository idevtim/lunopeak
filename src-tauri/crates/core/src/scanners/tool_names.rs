//! Other agents' tool names → Claude Code's, which the rest of the app
//! already understands: the Live feed's icons, tool stats, and above all
//! `node_wire`'s redaction, which only keeps (and scrubs) summaries of
//! `Bash`, `Read`, `Edit`, `Write`, `Glob`, `Grep`, `WebFetch` and `Skill`.
//! A name not listed here passes through unchanged, so its summary is
//! dropped when shared: the safe default.

pub fn canonical(name: &str) -> String {
    let mapped = match name {
        // Copilot CLI / Grok Build / Antigravity (Codeium heritage)
        "bash" | "shell" | "powershell" | "run_in_terminal" | "run_command" | "run_terminal_cmd" => "Bash",
        "view" | "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item" => "Read",
        "edit" | "str_replace" | "str_replace_editor" | "apply_patch" | "search_replace"
        | "replace_file_content" | "multi_replace_file_content" | "edit_file" => "Edit",
        "create" | "write" | "write_file" | "write_to_file" => "Write",
        "grep" | "rg" | "grep_search" | "codebase_search" => "Grep",
        "glob" | "find" | "list_dir" | "find_by_name" | "file_search" => "Glob",
        "web_fetch" | "fetch" | "read_url_content" => "WebFetch",
        "web_search" | "search_web" => "WebSearch",
        "task" | "invoke_subagent" => "Task",
        "skill" => "Skill",
        other => return other.to_string(),
    };
    mapped.to_string()
}

#[cfg(test)]
mod tests {
    use super::canonical;

    #[test]
    fn maps_known_names_and_keeps_the_rest() {
        assert_eq!(canonical("bash"), "Bash");
        assert_eq!(canonical("run_command"), "Bash");
        assert_eq!(canonical("view_file"), "Read");
        assert_eq!(canonical("replace_file_content"), "Edit");
        assert_eq!(canonical("read_url_content"), "WebFetch");
        assert_eq!(canonical("github/issue_read"), "github/issue_read");
    }
}
