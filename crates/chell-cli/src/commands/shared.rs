//! Shared infrastructure for all session types (terminal, claude, codex, gemini).

use anyhow::{Context, Result};
use chell_notifications::TodoItem;
use chell_notifications::PushClient;
use chell_relay::config::RelayConfig;
use chell_relay::credentials::{Credentials, CredentialsStore};
use chell_relay::session::SessionClient;
use chell_relay::RelayClient;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, error};

use super::config;

/// Global CLI options passed from top-level flags.
#[derive(Debug, Clone, Default)]
pub struct GlobalOpts {
    pub skip_permissions: bool,
    pub desktop_terminal_id: Option<String>,
    pub workspace_name: Option<String>,
}

/// Session type identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionType {
    Terminal,
    Claude,
    Codex,
    Gemini,
}

impl SessionType {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionType::Terminal => "terminal",
            SessionType::Claude => "claude",
            SessionType::Codex => "codex",
            SessionType::Gemini => "gemini",
        }
    }
}

impl std::fmt::Display for SessionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Loaded session context with authenticated clients.
#[allow(dead_code)]
pub struct SessionContext {
    pub relay_config: RelayConfig,
    pub credentials: Credentials,
    pub store: CredentialsStore,
    pub client: RelayClient,
    pub push_client: Option<PushClient>,
}

impl SessionContext {
    /// Load credentials (prompting login if needed), create REST + push clients.
    pub async fn load() -> Result<Self> {
        let relay_config = RelayConfig::default();
        let store = CredentialsStore::new(&config::chell_home());

        let credentials = match store.read() {
            Some(creds) => creds,
            None => {
                eprintln!("No credentials found. Starting login...\n");
                tracing::info!("No credentials found, starting login flow");
                super::auth::login(false).await?;
                store
                    .read()
                    .context("authentication succeeded but credentials could not be read")?
            }
        };

        let client = RelayClient::new(relay_config.clone(), &credentials);

        // Create push client if we have relay user info (for security mode)
        let push_client = {
            let security_mode = credentials
                .relay
                .as_ref()
                .map(|r| r.user.security_mode.as_str());
            let notif_config = chell_notifications::NotificationsConfig {
                server_url: relay_config.server_url.clone(),
                notifications_url: relay_config.notifications_url.clone(),
                notifications_api_key: relay_config.notifications_api_key.clone(),
            };
            Some(PushClient::new(
                notif_config,
                &credentials.token,
                security_mode,
            ))
        };

        Ok(Self {
            relay_config,
            credentials,
            store,
            client,
            push_client,
        })
    }
}

/// Build session metadata JSON for any session type.
pub fn build_metadata(
    session_type: SessionType,
    working_dir: &str,
    global_opts: &GlobalOpts,
    extra: Option<&serde_json::Value>,
) -> serde_json::Value {
    let hostname = gethostname::gethostname().to_string_lossy().to_string();

    // All sessions are PTY streams → sessionType is always "terminal" so
    // the mobile app renders the terminal/TUI view.  The `flavor` field
    // identifies what agent (if any) is running inside the terminal.
    let mut metadata = serde_json::json!({
        "path": working_dir,
        "host": hostname,
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "startedBy": "terminal",
        "lifecycleState": "running",
        "lifecycleStateSince": chrono::Utc::now().timestamp_millis(),
        "sessionType": "terminal",
    });

    // Add flavor for agent sessions
    match session_type {
        SessionType::Claude => {
            metadata["flavor"] = serde_json::json!("claude");
        }
        SessionType::Codex => {
            metadata["flavor"] = serde_json::json!("codex");
        }
        SessionType::Gemini => {
            metadata["flavor"] = serde_json::json!("gemini");
        }
        SessionType::Terminal => {}
    }

    // Add source if launched from desktop
    if global_opts.desktop_terminal_id.is_some() {
        metadata["source"] = serde_json::json!("desktop");
    }

    // Add workspace display name
    if let Some(ref name) = global_opts.workspace_name {
        metadata["workspaceDisplayName"] = serde_json::json!(name);
    }

    // Merge extra fields
    if let Some(extra) = extra {
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                metadata[k] = v.clone();
            }
        }
    }

    metadata
}

/// Build "ended" metadata for session cleanup.
pub fn build_end_metadata(
    session_type: SessionType,
    working_dir: &str,
    global_opts: &GlobalOpts,
    extra: Option<&serde_json::Value>,
) -> serde_json::Value {
    let mut metadata = build_metadata(session_type, working_dir, global_opts, extra);
    metadata["lifecycleState"] = serde_json::json!("ended");
    metadata["lifecycleStateSince"] = serde_json::json!(chrono::Utc::now().timestamp_millis());
    metadata
}

/// Run the keepalive loop: 5s heartbeat + 30s RPC re-registration.
pub async fn run_keepalive_loop(session: Arc<SessionClient>, thinking: Arc<Mutex<bool>>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
    let mut ticks = 0u64;
    loop {
        interval.tick().await;
        let is_thinking = *thinking.lock().await;
        if session.keep_alive(is_thinking).await.is_err() {
            break;
        }
        // Re-register RPCs every 30 seconds as a safety net
        ticks += 1;
        if ticks % 6 == 0 {
            session.re_register_all_rpcs().await.ok();
        }
    }
}

/// Run the key refresh event loop: handle EphemeralKeyChanged/DecryptionFailed.
pub async fn run_key_refresh_loop(session: Arc<SessionClient>) {
    let creds_store = CredentialsStore::new(&config::chell_home());
    while let Some(event) = session.recv_event().await {
        match event {
            chell_relay::transport::TransportEvent::Connected => {
                debug!("[TRANSPORT] connected");
            }
            chell_relay::transport::TransportEvent::Disconnected(reason) => {
                debug!("[TRANSPORT] disconnected: {reason}");
            }
            chell_relay::transport::TransportEvent::EphemeralKeyChanged
            | chell_relay::transport::TransportEvent::DecryptionFailed => {
                debug!("[TRANSPORT] key refresh triggered (event: {:?})", event);
                let fetch_result = session.rest.lock().await.fetch_encryption_key().await;
                if let Ok(Some(key_b64)) = fetch_result {
                    if let Ok(key) = chell_crypto::parse_key(&key_b64) {
                        session.set_key(key).await;
                        if let Some(mut creds) = creds_store.read() {
                            creds.secret = key;
                            if let Err(e) = creds_store.write(&creds) {
                                error!("[TRANSPORT] failed to persist new key: {e}");
                            }
                        }
                        debug!("[TRANSPORT] encryption key updated and persisted");
                    }
                }
            }
            chell_relay::transport::TransportEvent::Error(msg) => {
                error!("[TRANSPORT] error: {msg}");
            }
            _ => {}
        }
    }
}

/// Push notification helper with proper debounce logic.
///
/// Implements the Node.js CLI's "prompt finished" notification pattern:
///   1. ThinkingStopped → `schedule()` — records pending notification + debounce timestamp
///   2. ThinkingStarted (within 2s) → `cancel()` — tool chain still in progress
///   3. 500ms tick → `try_flush()` — after 2s debounce, checks all conditions before sending
///
/// Conditions checked before sending:
///   - Still not thinking
///   - Mobile not active (no input from phone in last 30s)
///   - No pending/in-progress tasks
///   - Not waiting for permission
///   - Prompt lasted > 3s
pub struct PushNotifier {
    pub push_client: PushClient,
    pub session_id: String,
    /// Pending notification: (prompt_start, session_name) set by `schedule()`
    pending: Option<(Option<Instant>, String)>,
    /// When the pending debounce was scheduled
    debounce_at: Option<Instant>,
    /// Timestamp (epoch secs) of last mobile input — shared with the RPC handler
    pub last_mobile_activity: Arc<AtomicI64>,
}

impl PushNotifier {
    pub fn new(push_client: PushClient, session_id: String) -> Self {
        Self {
            push_client,
            session_id,
            pending: None,
            debounce_at: None,
            last_mobile_activity: Arc::new(AtomicI64::new(0)),
        }
    }

    /// Schedule a "prompt finished" notification after a 2s debounce window.
    /// Called when ThinkingStopped fires.
    pub fn schedule(&mut self, prompt_start: Option<Instant>, session_name: String) {
        self.pending = Some((prompt_start, session_name));
        self.debounce_at = Some(Instant::now());
        debug!("[PUSH] scheduled prompt_complete (2s debounce)");
    }

    /// Cancel any pending notification. Called when ThinkingStarted fires
    /// (tool chain still in progress — Claude started working again within 2s).
    pub fn cancel(&mut self) {
        if self.pending.is_some() {
            debug!("[PUSH] cancelled pending prompt_complete (thinking resumed)");
        }
        self.pending = None;
        self.debounce_at = None;
    }

    /// Check if the debounce window has elapsed and all conditions are met, then send.
    /// Called on a periodic 500ms tick from the event loop.
    pub async fn try_flush(
        &mut self,
        waiting_for_permission: &Arc<AtomicBool>,
        todos: &Arc<Mutex<Vec<TodoItem>>>,
    ) -> Result<()> {
        // Nothing pending
        let debounce_at = match self.debounce_at {
            Some(t) => t,
            None => return Ok(()),
        };

        // 2s debounce not yet elapsed
        if debounce_at.elapsed() < Duration::from_secs(2) {
            return Ok(());
        }

        // Take the pending data (consume it regardless — we only attempt once per schedule)
        let (prompt_start, session_name) = match self.pending.take() {
            Some(p) => p,
            None => {
                self.debounce_at = None;
                return Ok(());
            }
        };
        self.debounce_at = None;

        // --- Condition checks ---

        // Prompt must have lasted > 3s
        if let Some(start) = prompt_start {
            if start.elapsed() < Duration::from_secs(3) {
                debug!("[PUSH] skipping notification — prompt too short");
                return Ok(());
            }
        }

        // Not waiting for permission
        if waiting_for_permission.load(Ordering::Relaxed) {
            debug!("[PUSH] skipping notification — waiting for permission");
            return Ok(());
        }

        // Mobile not active (no input in last 30s)
        let last_mobile = self.last_mobile_activity.load(Ordering::Relaxed);
        if last_mobile > 0 {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            if (now_secs - last_mobile) < 30 {
                debug!("[PUSH] skipping notification — mobile recently active");
                return Ok(());
            }
        }

        // No pending/in-progress tasks
        {
            let todo_list = todos.lock().await;
            let has_active = todo_list
                .iter()
                .any(|t| t.status == "pending" || t.status == "in_progress");
            if has_active {
                debug!("[PUSH] skipping notification — active tasks remain");
                return Ok(());
            }
        }

        // All conditions met — send notification
        self.push_client
            .send_to_all_devices(
                &session_name,
                "Prompt finished",
                Some(serde_json::json!({
                    "sessionId": self.session_id,
                    "type": "prompt_complete",
                })),
                Some(&self.session_id),
            )
            .await?;

        debug!("[PUSH] sent prompt_complete notification");
        Ok(())
    }
}

/// Newtype wrapper around `PtyHandle` to satisfy the orphan rule.
/// Implements `TerminalWriter` (from `chell-relay`) for `PtyHandle` (from `chell-terminal`).
pub struct PtyWriter(pub chell_terminal::pty::PtyHandle);

impl PtyWriter {
    pub fn clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
        self.0.clone_reader()
    }
}

impl chell_relay::ssh_server::TerminalWriter for PtyWriter {
    fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.0.write(data)
    }
    fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
        self.0.resize(cols, rows)
    }
    fn kill(&mut self) {
        self.0.kill()
    }
    fn wait(&mut self) -> anyhow::Result<(Option<u32>, Option<u32>)> {
        self.0.wait()
    }
}
