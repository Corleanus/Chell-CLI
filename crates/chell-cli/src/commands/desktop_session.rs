//! Desktop session file management for `~/.chell/desktop-sessions/{terminalId}.json`.
//!
//! Tracks which Chell relay session and agent sessions are associated with a
//! given desktop terminal tab.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tracing::debug;

use super::config;

/// Desktop session info stored per terminal ID.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopSession {
    pub chell_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// Get the desktop sessions directory path.
fn sessions_dir() -> PathBuf {
    config::chell_home().join("desktop-sessions")
}

/// Get the path for a specific terminal's session file.
fn session_path(terminal_id: &str) -> PathBuf {
    sessions_dir().join(format!("{terminal_id}.json"))
}

/// Read a desktop session file for a given terminal ID.
pub fn read(terminal_id: &str) -> Option<DesktopSession> {
    let path = session_path(terminal_id);
    let content = std::fs::read_to_string(&path).ok()?;
    let session: DesktopSession = serde_json::from_str(&content).ok()?;
    debug!(
        "[DESKTOP] read session for terminal {terminal_id}: chell={}",
        session.chell_session_id
    );
    Some(session)
}

/// Write a desktop session file, merging with any existing data.
///
/// Preserves agent session IDs from the existing file unless explicitly set
/// in the new session.
pub fn write(terminal_id: &str, session: &DesktopSession) -> Result<()> {
    let dir = sessions_dir();
    std::fs::create_dir_all(&dir)?;

    // Merge with existing data to preserve agent session IDs
    let merged = if let Some(existing) = read(terminal_id) {
        DesktopSession {
            chell_session_id: session.chell_session_id.clone(),
            claude_session_id: session
                .claude_session_id
                .clone()
                .or(existing.claude_session_id),
            codex_session_id: session
                .codex_session_id
                .clone()
                .or(existing.codex_session_id),
            gemini_session_id: session
                .gemini_session_id
                .clone()
                .or(existing.gemini_session_id),
            title: session.title.clone().or(existing.title),
            created_at: existing.created_at,
            updated_at: Some(chrono::Utc::now().timestamp_millis()),
        }
    } else {
        session.clone()
    };

    let json = serde_json::to_string_pretty(&merged)?;
    let path = session_path(terminal_id);
    std::fs::write(&path, json)?;

    debug!(
        "[DESKTOP] wrote session for terminal {terminal_id}: chell={}",
        merged.chell_session_id
    );
    Ok(())
}

/// Update the title in an existing desktop session file.
pub fn update_title(
    terminal_id: &str,
    title: &str,
    expected_chell_session_id: Option<&str>,
) -> Result<()> {
    if let Some(mut session) = read(terminal_id) {
        if let Some(expected) = expected_chell_session_id {
            if session.chell_session_id != expected {
                debug!(
                    "[DESKTOP] skip title update for terminal {terminal_id}: session mismatch expected={}, actual={}",
                    expected,
                    session.chell_session_id
                );
                return Ok(());
            }
        }
        session.title = Some(title.to_string());
        session.updated_at = Some(chrono::Utc::now().timestamp_millis());
        let json = serde_json::to_string_pretty(&session)?;
        std::fs::write(session_path(terminal_id), json)?;
        debug!("[DESKTOP] updated title for terminal {terminal_id}: {title}");
    }
    Ok(())
}

/// Update a specific agent session ID in the desktop session file.
pub fn update_agent_session_id(
    terminal_id: &str,
    agent_type: &str,
    agent_session_id: &str,
    expected_chell_session_id: Option<&str>,
) -> Result<()> {
    if let Some(mut session) = read(terminal_id) {
        if let Some(expected) = expected_chell_session_id {
            if session.chell_session_id != expected {
                debug!(
                    "[DESKTOP] skip {agent_type} session ID update for terminal {terminal_id}: session mismatch expected={}, actual={}",
                    expected,
                    session.chell_session_id
                );
                return Ok(());
            }
        }
        match agent_type {
            "claude" => session.claude_session_id = Some(agent_session_id.to_string()),
            "codex" => session.codex_session_id = Some(agent_session_id.to_string()),
            "gemini" => session.gemini_session_id = Some(agent_session_id.to_string()),
            _ => {}
        }
        session.updated_at = Some(chrono::Utc::now().timestamp_millis());
        let json = serde_json::to_string_pretty(&session)?;
        std::fs::write(session_path(terminal_id), json)?;
        debug!(
            "[DESKTOP] updated {agent_type} session ID for terminal {terminal_id}: {agent_session_id}"
        );
    }
    Ok(())
}
