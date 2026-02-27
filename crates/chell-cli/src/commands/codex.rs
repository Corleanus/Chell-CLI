//! `chell codex` command — run an OpenAI Codex CLI agent session.
//!
//! Spawns `codex` in a PTY, streams output to the relay.

use anyhow::Result;
use tracing::debug;

use super::agent_session::AgentConfig;
use super::desktop_session;
use super::shared::{GlobalOpts, SessionType};

/// Run the `chell codex` command — opens the interactive Codex CLI.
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

    let mut args = Vec::new();

    // Check for desktop session resume.
    // Always read the desktop session file when launched from Desktop,
    // even if --resume was passed (that's for the relay session).
    let mut effective_resume = resume.clone();
    if let Some(ref terminal_id) = global_opts.desktop_terminal_id {
        if let Some(ds) = desktop_session::read(terminal_id) {
            if ds.codex_session_id.is_some() {
                debug!("[CODEX] found desktop session, resuming relay session");
            }
            if effective_resume.is_none() {
                effective_resume = Some(ds.chell_session_id);
            }
        }
    }

    if global_opts.skip_permissions {
        args.push("--dangerously-skip-permissions".to_string());
    }

    let config = AgentConfig {
        session_type: SessionType::Codex,
        command: "codex".to_string(),
        args,
        working_dir,
        resume_id: effective_resume,
        extra_env: vec![],
        extra_metadata: None,
        interactive: true,
        title_file: None,
    };

    super::agent_session::run_agent_session(config, global_opts).await
}
