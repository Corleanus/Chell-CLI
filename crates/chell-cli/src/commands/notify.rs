//! `chell notify` command — send push notifications.
//!
//! Two modes:
//! - **Direct**: `chell notify "message"` — sends to all registered devices.
//! - **Hook**: `chell notify --hook` — reads JSON from stdin, sends permission_required
//!   notification. Used as Claude Code's `--permission-hook`.

use anyhow::{Context, Result};
use chell_notifications::{NotificationType, PushNotification, PushRequest};
use tracing::debug;

use super::shared::SessionContext;

/// Run the notify command.
pub async fn run(message: Option<String>, hook: bool) -> Result<()> {
    if hook {
        run_hook_mode().await
    } else {
        let msg = message.unwrap_or_else(|| "Notification from Chell CLI".to_string());
        run_direct_mode(&msg).await
    }
}

/// Direct mode: send a generic push notification to all devices.
async fn run_direct_mode(message: &str) -> Result<()> {
    let ctx = SessionContext::load().await?;
    let push_client = ctx
        .push_client
        .context("push client not available")?;

    eprintln!("Sending notification...");
    push_client
        .send_to_all_devices("Chell", message, None, None)
        .await?;
    eprintln!("Notification sent.");
    Ok(())
}

/// Hook mode: read JSON from stdin and send a permission_required notification.
///
/// Expected stdin JSON: `{ "tool": "...", "sessionId": "..." }`
async fn run_hook_mode() -> Result<()> {
    let ctx = SessionContext::load().await?;
    let push_client = ctx
        .push_client
        .context("push client not available")?;

    // Read JSON from stdin
    let input = {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read from stdin")?;
        buf
    };

    let payload: serde_json::Value =
        serde_json::from_str(&input).context("invalid JSON on stdin")?;

    let tool = payload
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let session_id = payload.get("sessionId").and_then(|v| v.as_str());

    debug!("[NOTIFY] hook mode: tool={tool}, sessionId={session_id:?}");

    // Fetch push tokens and send permission_required notification
    let tokens = push_client.fetch_push_tokens().await?;
    if tokens.is_empty() {
        debug!("[NOTIFY] no push tokens found");
        // Exit 0 — not an error, just no devices registered
        return Ok(());
    }

    let device_tokens: Vec<String> = tokens.into_iter().map(|t| t.token).collect();

    let request = PushRequest {
        device_tokens,
        notification: PushNotification {
            title: "Permission Required".into(),
            body: format!("Tool `{tool}` needs approval"),
            sound: Some("default".into()),
            data: Some(payload.clone()),
        },
        notification_type: NotificationType::PermissionRequired,
        priority: Some("high".into()),
        session_id: session_id.map(Into::into),
        session_name: None,
        is_e2e: None,
    };

    push_client.send_notification(&request).await?;
    debug!("[NOTIFY] permission_required notification sent");

    Ok(())
}
