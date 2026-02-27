//! `chell gemini` command — run a Gemini CLI agent session.
//!
//! Spawns `gemini` in a PTY, streams output to the relay.

use anyhow::Result;
use tracing::debug;

use super::agent_session::AgentConfig;
use super::desktop_session;
use super::shared::{GlobalOpts, SessionType};

/// Run the `chell gemini` command — opens the interactive Gemini CLI.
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

    let args = Vec::new();

    // Check for desktop session resume.
    // Always read the desktop session file when launched from Desktop,
    // even if --resume was passed (that's for the relay session).
    let mut effective_resume = resume.clone();
    if let Some(ref terminal_id) = global_opts.desktop_terminal_id {
        if let Some(ds) = desktop_session::read(terminal_id) {
            if ds.gemini_session_id.is_some() {
                debug!("[GEMINI] found desktop session, resuming relay session");
            }
            if effective_resume.is_none() {
                effective_resume = Some(ds.chell_session_id);
            }
        }
    }

    let config = AgentConfig {
        session_type: SessionType::Gemini,
        command: "gemini".to_string(),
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
