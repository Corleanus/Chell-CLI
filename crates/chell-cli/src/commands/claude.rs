//! `chell claude` command — run an interactive Claude Code agent session.
//!
//! Spawns `claude` in a PTY, streams output to the relay, and watches Claude's
//! JSONL session files (`~/.claude/projects/{path-hash}/{sessionId}.jsonl`) for
//! TaskCreate/TaskUpdate/TodoWrite tool calls to drive Live Activity updates.

use anyhow::Result;
use tracing::debug;

use super::agent_session::AgentConfig;
use super::desktop_session;
use super::shared::{GlobalOpts, SessionType};

/// Run the `chell claude` command — opens the interactive Claude Code CLI.
pub async fn run(
    resume: Option<String>,
    dir: Option<String>,
    global_opts: &GlobalOpts,
) -> Result<()> {
    let working_dir = dir.unwrap_or_else(|| {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .to_string_lossy()
            .to_string()
    });

    let mut args: Vec<String> = vec![];

    // Check if we should resume a Claude session from desktop session file.
    // Two separate concerns:
    //   1. Resume the Chell relay session (effective_resume → config.resume_id)
    //   2. Resume the Claude Code conversation (--resume <claudeSessionId> in args)
    // Desktop always passes --resume <chellSessionId> for the relay, but we still
    // need to read the desktop session file to get the Claude Code session ID.
    let mut effective_resume = resume.clone();
    if let Some(ref terminal_id) = global_opts.desktop_terminal_id {
        if let Some(ds) = desktop_session::read(terminal_id) {
            // Only resume Claude Code conversation if we're resuming the same Chell session
            // (prevents stale desktop session files from forcing an invalid Claude resume).
            let same_relay_session = effective_resume
                .as_ref()
                .map(|sid| sid == &ds.chell_session_id)
                .unwrap_or(true);

            if same_relay_session {
                if let Some(ref claude_sid) = ds.claude_session_id {
                    debug!("[CLAUDE] resuming Claude Code session from desktop file: {claude_sid}");
                    args.push("--resume".to_string());
                    args.push(claude_sid.clone());
                }
            } else {
                debug!(
                    "[CLAUDE] skipping Claude resume: relay session mismatch (resume={:?}, desktop={})",
                    effective_resume,
                    ds.chell_session_id
                );
            }

            // Fall back to desktop file's chell session ID if --resume wasn't passed
            if effective_resume.is_none() {
                effective_resume = Some(ds.chell_session_id);
            }
        }
    }

    if global_opts.skip_permissions {
        args.push("--dangerously-skip-permissions".to_string());
    }

    // MCP auto-titling: create title file and pass MCP config to Claude
    let mcp_title_dir = super::config::chell_home().join("mcp-titles");
    std::fs::create_dir_all(&mcp_title_dir).ok();
    let title_file = mcp_title_dir.join(format!("{}.txt", uuid::Uuid::new_v4()));

    let chell_bin = std::env::current_exe()
        .unwrap_or_else(|_| std::path::PathBuf::from("chell"))
        .to_string_lossy()
        .to_string();

    let mcp_config = serde_json::json!({
        "mcpServers": {
            "chell": {
                "command": chell_bin,
                "args": ["mcp-server", "--title-file", title_file.to_string_lossy()]
            }
        }
    });
    args.push("--mcp-config".to_string());
    args.push(mcp_config.to_string());

    let system_prompt = r#"When the user sends their first message in a new chat, call the tool "mcp__chell__change_title" to set a chat title (keep titles under 30 characters for mobile display). When you think the chat title is not relevant anymore - call the tool again to change it. When the chat name is too generic and you have a chance to make it more specific - call the tool again to change it."#;
    args.push("--append-system-prompt".to_string());
    args.push(system_prompt.to_string());

    let config = AgentConfig {
        session_type: SessionType::Claude,
        command: "claude".to_string(),
        args,
        working_dir,
        resume_id: effective_resume,
        extra_env: vec![],
        extra_metadata: None,
        interactive: true,
        title_file: Some(title_file),
    };

    super::agent_session::run_agent_session(config, global_opts).await
}
