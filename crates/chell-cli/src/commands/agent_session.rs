//! Shared agent session runner — the core framework for Claude, Codex, and Gemini.
//!
//! Spawns the agent CLI in a PTY, streams output to the relay, and watches the
//! agent's JSONL session files for task/todo updates to drive Live Activity.

use anyhow::{Context, Result};
use base64::{engine::general_purpose, Engine};
use chell_notifications::TodoItem;
use chell_relay::session::SessionClient;
use chell_relay::ssh_server::{SshSession, TerminalSshServer, TerminalWriter};
use chell_relay::ws_stream::WebSocketStream;
#[cfg(windows)]
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::desktop_session;
use super::session_watcher::{self, WatcherEvent};
use super::shared::{
    build_end_metadata, build_metadata, run_keepalive_loop, run_key_refresh_loop, GlobalOpts,
    PtyWriter, PushNotifier, SessionContext, SessionType,
};

/// How long (in seconds) mobile resize takes priority over desktop SIGWINCH / stdin resize.
#[cfg(not(windows))]
const MOBILE_SIZE_PRIORITY_SECS: i64 = 2;

#[cfg(windows)]
fn key_event_to_bytes(key: KeyEvent) -> Option<Vec<u8>> {
    match key.code {
        KeyCode::Char(c) => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                if c.eq_ignore_ascii_case(&'c') {
                    return None;
                }
                if c.is_ascii_alphabetic() {
                    let upper = c.to_ascii_uppercase() as u8;
                    return Some(vec![upper - b'@']); // Ctrl+A..Z => 0x01..0x1A
                }
            }
            Some(c.to_string().into_bytes())
        }
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Backspace => Some(vec![0x7f]),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Left => Some(b"\x1b[D".to_vec()),
        KeyCode::Right => Some(b"\x1b[C".to_vec()),
        KeyCode::Up => Some(b"\x1b[A".to_vec()),
        KeyCode::Down => Some(b"\x1b[B".to_vec()),
        KeyCode::Home => Some(b"\x1b[H".to_vec()),
        KeyCode::End => Some(b"\x1b[F".to_vec()),
        KeyCode::PageUp => Some(b"\x1b[5~".to_vec()),
        KeyCode::PageDown => Some(b"\x1b[6~".to_vec()),
        KeyCode::Delete => Some(b"\x1b[3~".to_vec()),
        KeyCode::Insert => Some(b"\x1b[2~".to_vec()),
        _ => None,
    }
}

/// Check if PTY output contains any of Claude Code's spinner characters.
/// These Unicode glyphs animate while Claude is thinking.
/// See: Chell-CLI/README.md "Terminal Status Detection" section.
fn has_spinner_chars(data: &[u8]) -> bool {
    let s = String::from_utf8_lossy(data);
    s.chars().any(|c| matches!(c,
        '\u{2731}'..='\u{2739}' | // ✱✲✳✴✵✶✷✸✹
        '\u{273B}'..='\u{274B}' | // ✻✼✽✾✿❀❁❂❃❄❅❆❇❈❉❊❋
        '\u{2807}' | '\u{280B}' | '\u{2819}' | '\u{2839}' | '\u{2838}' |
        '\u{283C}' | '\u{2834}' | '\u{2826}' | '\u{2827}' | '\u{280F}'   // ⠇⠋⠙⠹⠸⠼⠴⠦⠧⠏
    ))
}

fn emit_osc(command: &str, value: &str) {
    // OSC format: ESC ] 777 ; chell ; <command> ; <value> BEL
    let sequence = format!("\x1b]777;chell;{};{}\x07", command, value);
    let _ = std::io::stdout().write_all(sequence.as_bytes());
    let _ = std::io::stdout().flush();
}

fn emit_status(status: &str) {
    emit_osc("status", status);
}

fn emit_unread(unread: bool) {
    emit_osc("unread", if unread { "true" } else { "false" });
}

fn emit_permission_type(permission_type: &str) {
    emit_osc("permission-type", permission_type);
}

fn clear_permission_state(
    waiting_for_permission: &Arc<std::sync::atomic::AtomicBool>,
    emit_idle: bool,
    desktop_bubbles_enabled: bool,
) {
    if waiting_for_permission.swap(false, Ordering::Relaxed) {
        if desktop_bubbles_enabled && emit_idle {
            emit_status("idle");
            emit_unread(true);
        }
    }
}

fn emit_thinking_state(
    waiting_for_permission: &Arc<std::sync::atomic::AtomicBool>,
    thinking: bool,
    desktop_bubbles_enabled: bool,
) {
    if !desktop_bubbles_enabled {
        return;
    }

    // Match legacy behavior: don't override permission status while waiting.
    if waiting_for_permission.load(Ordering::Relaxed) {
        return;
    }

    emit_status(if thinking { "thinking" } else { "idle" });
    if thinking {
        emit_unread(false);
    } else {
        emit_unread(true);
    }
}

fn detect_permission_prompt(data: &str) -> Option<&'static str> {
    let lower = data.to_ascii_lowercase();
    let has_permission_word = lower.contains("permission")
        || lower.contains("approval")
        || lower.contains("approve")
        || lower.contains("allow")
        || lower.contains("deny");
    let has_prompt_words = lower.contains("requires your")
        || lower.contains("needs your")
        || lower.contains("allow once")
        || lower.contains("allow for session")
        || lower.contains("deny once")
        || lower.contains("for this session")
        || lower.contains("yes, allow")
        || lower.contains("no, deny");
    let looks_like_permission_prompt = (has_permission_word && has_prompt_words)
        || lower.contains("requires your approval")
        || lower.contains("needs your approval");

    if !looks_like_permission_prompt {
        return None;
    }

    if lower.contains("bash") {
        return Some("bash");
    }
    if lower.contains("write") || lower.contains("edit") {
        return Some("file-write");
    }
    if lower.contains("read") {
        return Some("file-read");
    }
    if lower.contains("mcp") {
        return Some("mcp");
    }
    Some("unknown")
}

/// Configuration for an agent session.
pub struct AgentConfig {
    pub session_type: SessionType,
    /// Command to execute (e.g., "claude", "codex", "gemini")
    pub command: String,
    /// Arguments to pass to the command
    pub args: Vec<String>,
    /// Working directory
    pub working_dir: String,
    /// Resume an existing relay session by ID
    pub resume_id: Option<String>,
    /// Extra environment variables for the PTY
    pub extra_env: Vec<(String, String)>,
    /// Extra metadata fields to include
    pub extra_metadata: Option<serde_json::Value>,
    /// Whether to forward local stdin to the PTY (true for interactive agents)
    pub interactive: bool,
    /// Path to MCP title file (for Claude sessions with MCP auto-titling)
    pub title_file: Option<PathBuf>,
}

/// Run a complete agent session: spawn PTY, connect to relay, stream output,
/// watch JSONL session files for tasks, handle RPCs.
pub async fn run_agent_session(
    config: AgentConfig,
    global_opts: &GlobalOpts,
) -> Result<()> {
    let desktop_bubbles_enabled = config.session_type != SessionType::Codex;

    // 1. Load credentials and clients
    let ctx = SessionContext::load().await?;

    // 2. Build metadata
    let mut metadata = build_metadata(
        config.session_type,
        &config.working_dir,
        global_opts,
        config.extra_metadata.as_ref(),
    );

    // 3. Create or resume relay session
    let session = if let Some(ref sid) = config.resume_id {
        info!("Resuming session: {sid}");
        match ctx.client.get_session(sid).await? {
            Some(s) => {
                // Preserve the session summary from the old metadata
                if let Some(ref old_meta) = s.metadata {
                    if let Some(summary) = old_meta.get("summary") {
                        metadata["summary"] = summary.clone();
                    }
                }
                s
            }
            None => {
                info!("Session not found, creating new session...");
                let tag = Uuid::new_v4().to_string();
                ctx.client
                    .create_session(&tag, &metadata, Some(&serde_json::json!({})))
                    .await?
            }
        }
    } else {
        let tag = Uuid::new_v4().to_string();
        ctx.client
            .create_session(&tag, &metadata, Some(&serde_json::json!({})))
            .await?
    };

    debug!(
        "[AGENT:{}] session: {}",
        config.session_type.as_str(),
        session.id
    );

    // 4. Write desktop session file if launched from desktop
    if let Some(ref terminal_id) = global_opts.desktop_terminal_id {
        // Preserve title from old metadata summary
        let title = metadata.get("summary")
            .and_then(|s| s.get("text"))
            .and_then(|t| t.as_str())
            .map(|t| t.to_string());
        let ds = desktop_session::DesktopSession {
            chell_session_id: session.id.clone(),
            claude_session_id: None,
            codex_session_id: None,
            gemini_session_id: None,
            title,
            created_at: chrono::Utc::now().timestamp_millis(),
            updated_at: None,
        };
        desktop_session::write(terminal_id, &ds).ok();
    }

    // 5. Connect Socket.IO
    let session_client = SessionClient::new(ctx.relay_config, &ctx.credentials, session.clone());

    info!("Connecting to server...");
    session_client.connect().await?;
    info!("Connected to server");

    session_client.update_metadata(&metadata).await.ok();

    info!(session_id = %session.id, command = %config.command, directory = %config.working_dir, "Agent session started");

    // 6. Get terminal size and spawn PTY
    let (cols, rows) = terminal::size().unwrap_or((80, 24));

    let pty = chell_terminal::pty::PtyHandle::spawn(
        &config.command,
        &config.working_dir,
        cols,
        rows,
        &session.id,
        config.session_type.as_str(),
        config.args.clone(),
        config.extra_env,
    )
    .context("failed to spawn agent process")?;

    let pty = PtyWriter(pty);
    let mut pty_reader = pty.clone_reader().context("failed to clone PTY reader")?;
    let pty_writer: Arc<Mutex<Box<dyn TerminalWriter>>> = Arc::new(Mutex::new(Box::new(pty)));

    // Shared PTY size — updated by SIGWINCH / desktop stdin, read by attach handler.
    // Packs (cols, rows) into a single u32: high 16 bits = cols, low 16 bits = rows.
    let pty_size = Arc::new(AtomicU32::new(((cols as u32) << 16) | (rows as u32)));

    // vt100 virtual terminal — processes PTY output for clean snapshots and diffs.
    let vt_parser = Arc::new(tokio::sync::Mutex::new(
        vt100::Parser::new(rows, cols, 0), // rows, cols, scrollback
    ));
    // Monotonic sequence counter for terminal output chunks.
    let output_seq = Arc::new(AtomicU64::new(1));

    // Brief pause for server auth (reduced from 1s)
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Shared mobile activity timestamp — updated by terminal:stdin RPC, read by PushNotifier
    let last_mobile_activity = Arc::new(AtomicI64::new(0));

    // On Windows, tracks whether mobile has resized to different dimensions than desktop.
    // When true, stdout is suppressed and a banner is shown until desktop reclaims control.
    #[cfg(windows)]
    let mobile_controlling = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Check server capabilities for SSH terminal support
    let ssh_supported = {
        let rest = session_client.rest.lock().await;
        match rest.fetch_capabilities().await {
            Ok(caps) => {
                info!("[AGENT] Server capabilities: ssh_terminal={}", caps.ssh_terminal);
                caps.ssh_terminal
            }
            Err(e) => {
                warn!("[AGENT] capabilities check failed (falling back to Socket.IO): {e}");
                false
            }
        }
    };

    // Start SSH-over-WebSocket if supported
    let ssh_session: Option<Arc<SshSession>> = if ssh_supported {
        info!("[AGENT] SSH supported, establishing transport...");
        let server_url = session_client.server_url().to_string();
        let token = session_client.token().to_string();
        let ws_scheme = if server_url.starts_with("https") { "wss" } else { "ws" };
        let host = server_url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        let ssh_ws_url = format!(
            "{ws_scheme}://{host}/v1/terminal/{}/ssh?token={}",
            session.id,
            urlencoding::encode(&token)
        );
        info!("[AGENT] Connecting SSH WebSocket...");

        match tokio_tungstenite::connect_async(&ssh_ws_url).await {
            Ok((ws, _)) => {
                let ws_stream = WebSocketStream::new(ws);
                match TerminalSshServer::start(
                    ws_stream,
                    pty_writer.clone(),
                    pty_size.clone(),
                    last_mobile_activity.clone(),
                )
                .await
                {
                    Ok(session) => {
                        info!("[AGENT] SSH transport established");
                        Some(Arc::new(session))
                    }
                    Err(e) => {
                        warn!("[AGENT] SSH server start failed, falling back to v1: {e}");
                        None
                    }
                }
            }
            Err(e) => {
                warn!("[AGENT] SSH WebSocket connect failed, falling back to Socket.IO: {e}");
                None
            }
        }
    } else {
        info!("[AGENT] SSH not supported, using Socket.IO transport");
        None
    };

    // 7. Register RPC handlers — always register as fallback, even when SSH is active.
    // Mobile may still use Socket.IO until the SSH bridge is confirmed working.
    {
        let pty_for_stdin = pty_writer.clone();
        let mobile_activity_for_stdin = last_mobile_activity.clone();
        session_client
            .register_rpc_handler("terminal:stdin", move |params| {
                let pty = pty_for_stdin.clone();
                let mobile_ts = mobile_activity_for_stdin.clone();
                async move {
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    mobile_ts.store(now_secs, Ordering::Relaxed);

                    let data_b64 = params
                        .get("dataBase64")
                        .or_else(|| params.get("data"))
                        .or_else(|| params.get("d"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if let Ok(bytes) = general_purpose::STANDARD.decode(data_b64) {
                        let mut pty = pty.lock().await;
                        let _ = pty.write_stdin(&bytes);
                    }
                    serde_json::json!({"ok": true})
                }
            })
            .await
            .ok();

        // On Windows, mobile resize requests are ignored - we stream full terminal output
        // and let mobile scale to fit. On other platforms, mobile can resize the PTY.
        #[cfg(not(windows))]
        {
            let pty_for_resize_rpc = pty_writer.clone();
            let pty_size_for_resize = pty_size.clone();
            let vt_for_resize = vt_parser.clone();
            let mobile_activity_for_resize = last_mobile_activity.clone();
            session_client
                .register_rpc_handler("terminal:resize", move |params| {
                    let pty = pty_for_resize_rpc.clone();
                    let size = pty_size_for_resize.clone();
                    let vt = vt_for_resize.clone();
                    let mobile_ts = mobile_activity_for_resize.clone();
                    async move {
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as i64;
                        mobile_ts.store(now_secs, Ordering::Relaxed);

                        let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(80) as u16;
                        let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(24) as u16;
                        if cols > 0 && rows > 0 {
                            pty.lock().await.resize(cols, rows).ok();
                            size.store(((cols as u32) << 16) | (rows as u32), Ordering::Relaxed);
                            vt.lock().await.set_size(rows, cols);
                            debug!("[AGENT] mobile resize: {cols}x{rows}");
                        }
                        serde_json::json!({"ok": true, "cols": cols, "rows": rows})
                    }
                })
                .await
                .ok();
        }
        #[cfg(windows)]
        {
            // No-op resize handler for Windows - just acknowledge the request
            session_client
                .register_rpc_handler("terminal:resize", move |params| {
                    async move {
                        let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(80) as u16;
                        let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(24) as u16;
                        serde_json::json!({"ok": true, "cols": cols, "rows": rows})
                    }
                })
                .await
                .ok();
        }

        let pty_for_close = pty_writer.clone();
        session_client
            .register_rpc_handler("terminal:close", move |_params| {
                let pty = pty_for_close.clone();
                async move {
                    pty.lock().await.kill();
                    serde_json::json!({"ok": true})
                }
            })
            .await
            .ok();
    }

    // terminal:attach stays on Socket.IO regardless of transport
    let vt_for_attach = vt_parser.clone();
    let pty_size_for_attach = pty_size.clone();
    let output_seq_for_attach = output_seq.clone();
    session_client
        .register_rpc_handler("terminal:attach", move |_params| {
            let vt = vt_for_attach.clone();
            let pty_size = pty_size_for_attach.clone();
            let seq = output_seq_for_attach.clone();
            async move {
                let latest_seq = seq.load(Ordering::Relaxed).saturating_sub(1);
                let packed = pty_size.load(Ordering::Relaxed);
                let cols = (packed >> 16) as u16;
                let rows = (packed & 0xFFFF) as u16;

                let snapshot_b64 = {
                    let vt = vt.lock().await;
                    let screen = vt.screen();
                    let mut snapshot = screen.contents_formatted();
                    snapshot.extend_from_slice(&screen.cursor_state_formatted());
                    general_purpose::STANDARD.encode(&snapshot)
                };

                serde_json::json!({
                    "ok": true,
                    "latestSeq": latest_seq,
                    "truncated": false,
                    "cols": cols,
                    "rows": rows,
                    "chunks": [],
                    "snapshot": snapshot_b64,
                })
            }
        })
        .await
        .ok();

    // session:rename RPC
    let session_arc = Arc::new(session_client);
    let session_for_rename = session_arc.clone();
    let relay_session_id_for_rename = session.id.clone();
    let desktop_tid_for_rename = global_opts.desktop_terminal_id.clone();
    let session_type_for_rename = config.session_type;
    let working_dir_for_rename = config.working_dir.clone();
    let global_opts_for_rename = global_opts.clone();
    session_arc
        .register_rpc_handler("session:rename", move |params| {
            let session = session_for_rename.clone();
            let relay_session_id = relay_session_id_for_rename.clone();
            let desktop_tid = desktop_tid_for_rename.clone();
            let working_dir = working_dir_for_rename.clone();
            let global_opts = global_opts_for_rename.clone();
            async move {
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                if !name.is_empty() {
                    let mut meta = build_metadata(
                        session_type_for_rename,
                        &working_dir,
                        &global_opts,
                        None,
                    );
                    meta["summary"] = serde_json::json!({
                        "text": name,
                        "updatedAt": chrono::Utc::now().timestamp_millis(),
                    });
                    session.update_metadata(&meta).await.ok();

                    if let Some(ref tid) = desktop_tid {
                        desktop_session::update_title(tid, name, Some(&relay_session_id)).ok();
                    }

                    debug!("[AGENT] session renamed to: {name}");
                }

                serde_json::json!({"ok": true})
            }
        })
        .await
        .ok();

    // 8. Set up raw mode if interactive
    if config.interactive {
        terminal::enable_raw_mode().context("failed to enable raw mode")?;
    }

    // Shared state
    let thinking = Arc::new(Mutex::new(false));
    let prompt_start: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
    let session_start = std::time::Instant::now();
    let waiting_for_permission = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiting_for_permission_for_output = waiting_for_permission.clone();
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    // Cross-platform Ctrl+C handling.
    // On Windows in raw mode, Ctrl+C may arrive as ETX (0x03) instead of SIGINT.
    let shutdown_for_signal = shutdown_tx.clone();
    let ctrl_c_handle = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            debug!("[AGENT] received Ctrl+C signal");
            let _ = shutdown_for_signal.send(true);
        }
    });

    // Channel for PTY output → relay — sized for interactive streaming (Claude Code TUI)
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel::<(u64, String, Vec<u8>)>(512);

    // Channel for PTY spinner detection → spinner monitor
    let (spinner_tx, spinner_rx) = tokio::sync::mpsc::channel::<()>(16);
    let detect_pty_spinners = config.session_type == SessionType::Claude;

    // Relay sender task — routes output via SSH or Socket.IO
    let session_for_output = session_arc.clone();
    let ssh_for_output = ssh_session.clone();
    let sender_handle = tokio::spawn(async move {
        let mut send_count: u64 = 0;
        let mut total_bytes: usize = 0;
        let mut last_log = std::time::Instant::now();

        while let Some((seq, b64, raw)) = output_rx.recv().await {
            let send_start = std::time::Instant::now();
            let len = raw.len();
            debug!("[RELAY-SEND] received {} bytes from PTY, seq={}", len, seq);

            let mut sent_via_ssh = false;
            if let Some(ref ssh) = ssh_for_output {
                // SSH path: send raw bytes through SSH channel
                match ssh.send_data(&raw).await {
                    Ok(true) => sent_via_ssh = true,
                    Ok(false) => {} // No channels open, fall back to Socket.IO
                    Err(e) => warn!("[AGENT] SSH data send failed: {e}"),
                }
            }
            // Fall back to Socket.IO if SSH not available or no channels open
            if !sent_via_ssh {
                if let Err(e) = session_for_output.send_terminal_output(&b64, Some(seq)).await {
                    warn!("[AGENT] failed to forward terminal-output seq={seq}: {e}");
                }
            }

            let send_time = send_start.elapsed();
            send_count += 1;
            total_bytes += len;

            // Log stats every 2 seconds
            if last_log.elapsed().as_secs() >= 2 {
                debug!(
                    "[RELAY-SEND] {} sends, {} bytes total, last send: {}ms, {} bytes",
                    send_count, total_bytes, send_time.as_millis(), len
                );
                last_log = std::time::Instant::now();
            }

            // Warn if a single send takes too long
            if send_time.as_millis() > 100 {
                warn!("[RELAY-SEND] slow send: {}ms for {} bytes", send_time.as_millis(), len);
            }
        }
    });

    // 9. Blocking PTY reader → stdout + relay + vt100 state + spinner detection
    let vt_for_output = vt_parser.clone();
    let output_seq_for_reader = output_seq.clone();
    #[cfg(windows)]
    let mobile_controlling_for_output = mobile_controlling.clone();
    let output_handle = tokio::task::spawn_blocking(move || {
        let mut buf = [0u8; 8192];
        let start = std::time::Instant::now();
        let startup_grace = std::time::Duration::from_millis(500);
        let mut spinner_tail: Vec<u8> = Vec::new();
        const SPINNER_TAIL_BYTES: usize = 16;
        let waiting_for_permission = waiting_for_permission_for_output.clone();
        let desktop_bubbles_enabled = desktop_bubbles_enabled;

        loop {
            match pty_reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let data = &buf[..n];
                    // On Windows, skip stdout when mobile is controlling to avoid corruption.
                    #[cfg(windows)]
                    let should_write = !mobile_controlling_for_output.load(Ordering::Relaxed);
                    #[cfg(not(windows))]
                    let should_write = true;
                    if should_write {
                        let _ = std::io::stdout().write_all(data);
                        let _ = std::io::stdout().flush();
                    }

                    // Feed vt100 parser (for clean snapshots on attach).
                    {
                        let mut vt = vt_for_output.blocking_lock();
                        vt.process(data);
                    }

                    // Send raw bytes to mobile — vt100 diffs are too lossy for
                    // realtime TUI streaming (miss animations, partial redraws).
                    let raw = data.to_vec();
                    let b64 = general_purpose::STANDARD.encode(data);
                    let seq = output_seq_for_reader.fetch_add(1, Ordering::Relaxed);
                    if output_tx.try_send((seq, b64, raw)).is_err() {
                        // Channel full or closed — log for diagnostics
                        debug!("[PTY] output channel full, dropping frame seq={seq}");
                    }

                    // Detect spinner characters after startup grace period
                    if detect_pty_spinners && start.elapsed() > startup_grace {
                        // Include a small byte tail from the previous chunk so UTF-8 spinner
                        // glyphs split across reads are still detectable.
                        let has_spinner = if spinner_tail.is_empty() {
                            has_spinner_chars(data)
                        } else {
                            let mut scan = Vec::with_capacity(spinner_tail.len() + data.len());
                            scan.extend_from_slice(&spinner_tail);
                            scan.extend_from_slice(data);
                            has_spinner_chars(&scan)
                        };

                        if has_spinner {
                            // Spinner means Claude resumed work; clear any permission wait UI.
                            clear_permission_state(
                                &waiting_for_permission,
                                false,
                                desktop_bubbles_enabled,
                            );
                            spinner_tx.try_send(()).ok();
                        }

                        spinner_tail.clear();
                        if data.len() >= SPINNER_TAIL_BYTES {
                            spinner_tail.extend_from_slice(&data[data.len() - SPINNER_TAIL_BYTES..]);
                        } else {
                            spinner_tail.extend_from_slice(data);
                        }
                    }

                    // Heuristic permission detection for Desktop terminal badges.
                    // Legacy CLI used a permission hook; Rust CLI currently infers from PTY output.
                    let text = String::from_utf8_lossy(data);
                    if text.to_ascii_lowercase().contains("interrupted") {
                        clear_permission_state(
                            &waiting_for_permission,
                            true,
                            desktop_bubbles_enabled,
                        );
                    }
                    if let Some(permission_type) = detect_permission_prompt(&text) {
                        waiting_for_permission.store(true, Ordering::Relaxed);
                        if desktop_bubbles_enabled {
                            emit_status("permission");
                            emit_permission_type(permission_type);
                        }
                    }
                }
                Err(e) => {
                    debug!("[PTY] read error: {e}");
                    break;
                }
            }
        }
    });

    // Local stdin forwarding (if interactive)
    // Also checks terminal size on each keystroke — when the user clicks back
    // into the desktop terminal after the mobile app resized the PTY, this
    // restores the correct desktop dimensions immediately.
    // Stdin forwarding uses a channel to avoid block_on() per keystroke.
    // The blocking thread just reads and sends; an async task handles PTY write + resize.
    let (stdin_handle, stdin_processor_handle, win_resize_handle) = if config.interactive {
        let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        #[cfg(windows)]
        let (resize_tx, resize_rx) = tokio::sync::mpsc::channel::<(u16, u16)>(4);
        #[cfg(windows)]
        let shutdown_for_stdin_reader = shutdown_tx.clone();

        let reader = tokio::task::spawn_blocking(move || {
            #[cfg(windows)]
            {
                loop {
                    match event::poll(std::time::Duration::from_millis(100)) {
                        Ok(true) => match event::read() {
                            Ok(Event::Key(key)) => {
                                // Windows emits key press/release events; only forward presses/repeats.
                                if matches!(key.kind, KeyEventKind::Release) {
                                    continue;
                                }
                                if key.modifiers.contains(KeyModifiers::CONTROL)
                                    && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
                                {
                                    debug!("[AGENT] Ctrl+C key event detected");
                                    let _ = shutdown_for_stdin_reader.send(true);
                                    continue;
                                }
                                if let Some(bytes) = key_event_to_bytes(key) {
                                    if stdin_tx.blocking_send(bytes).is_err() {
                                        break;
                                    }
                                }
                            }
                            Ok(Event::Resize(cols, rows)) => {
                                let _ = resize_tx.blocking_send((cols, rows));
                            }
                            Ok(_) => {}
                            Err(e) => {
                                debug!("[STDIN] event read error: {e}");
                                break;
                            }
                        },
                        Ok(false) => {}
                        Err(e) => {
                            debug!("[STDIN] event poll error: {e}");
                            break;
                        }
                    }
                }
            }

            #[cfg(not(windows))]
            {
                let stdin = std::io::stdin();
                let mut buf = [0u8; 1024];
                loop {
                    match stdin.lock().read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if stdin_tx.blocking_send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            debug!("[STDIN] read error: {e}");
                            break;
                        }
                    }
                }
            }
        });

        let pty_for_stdin = pty_writer.clone();
        let pty_size_for_stdin = pty_size.clone();
        let session_for_stdin = session_arc.clone();
        let vt_for_stdin = vt_parser.clone();
        let shutdown_for_stdin = shutdown_tx.clone();
        #[cfg(not(windows))]
        let mobile_activity_for_stdin_processor = last_mobile_activity.clone();
        let processor = tokio::spawn(async move {
            while let Some(data) = stdin_rx.recv().await {
                if cfg!(windows) && data.contains(&0x03) {
                    debug!("[AGENT] received Ctrl+C byte from stdin on Windows");
                    let _ = shutdown_for_stdin.send(true);
                    continue;
                }

                // On Windows, always sync to desktop size (no mobile priority check).
                // On other platforms, check mobile priority window.
                #[cfg(not(windows))]
                let should_check_resize = {
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    let last_mobile_secs = mobile_activity_for_stdin_processor.load(Ordering::Relaxed);
                    let mobile_recently_active =
                        last_mobile_secs > 0 && (now_secs - last_mobile_secs) <= MOBILE_SIZE_PRIORITY_SECS;
                    !mobile_recently_active
                };
                #[cfg(windows)]
                let should_check_resize = true;

                if should_check_resize {
                    if let Ok((term_cols, term_rows)) = terminal::size() {
                        let packed = pty_size_for_stdin.load(Ordering::Relaxed);
                        let pty_cols = (packed >> 16) as u16;
                        let pty_rows = (packed & 0xFFFF) as u16;
                        if term_cols != pty_cols || term_rows != pty_rows {
                            pty_for_stdin.lock().await.resize(term_cols, term_rows).ok();
                            pty_size_for_stdin.store(
                                ((term_cols as u32) << 16) | (term_rows as u32),
                                Ordering::Relaxed,
                            );
                            vt_for_stdin.lock().await.set_size(term_rows, term_cols);
                            session_for_stdin.send_terminal_resized(term_cols, term_rows).await.ok();
                            debug!("[STDIN] resized PTY to {term_cols}x{term_rows}");
                        }
                    }
                }
                pty_for_stdin.lock().await.write_stdin(&data).ok();
            }
        });

        // Windows resize handler — equivalent of SIGWINCH for Windows.
        // Crossterm fires Event::Resize when the console window is resized.
        // Without this, resize is only detected on the next keystroke, causing
        // ConPTY to reflow its buffer out of sync with the terminal emulator,
        // which results in duplicated lines.
        //
        // On Windows, desktop ALWAYS takes priority - we don't resize for mobile.
        // Mobile app will scale the full terminal output to fit its screen.
        #[cfg(windows)]
        let win_resize = {
            let pty_for_resize = pty_writer.clone();
            let pty_size_for_resize = pty_size.clone();
            let session_for_resize = session_arc.clone();
            let vt_for_resize = vt_parser.clone();
            let mut resize_rx = resize_rx;
            Some(tokio::spawn(async move {
                while let Some((cols, rows)) = resize_rx.recv().await {
                    if cols == 0 || rows == 0 {
                        continue;
                    }
                    let packed = pty_size_for_resize.load(Ordering::Relaxed);
                    let current_cols = (packed >> 16) as u16;
                    let current_rows = (packed & 0xFFFF) as u16;
                    if cols != current_cols || rows != current_rows {
                        pty_for_resize.lock().await.resize(cols, rows).ok();
                        pty_size_for_resize.store(
                            ((cols as u32) << 16) | (rows as u32),
                            Ordering::Relaxed,
                        );
                        vt_for_resize.lock().await.set_size(rows, cols);
                        session_for_resize
                            .send_terminal_resized(cols, rows)
                            .await
                            .ok();
                        debug!("[AGENT] Windows resize: resized PTY to {cols}x{rows}");
                    }
                }
            }))
        };
        #[cfg(not(windows))]
        let win_resize: Option<tokio::task::JoinHandle<()>> = None;

        (Some(reader), Some(processor), win_resize)
    } else {
        (None, None, None)
    };

    // Keepalive loop
    let session_for_keepalive = session_arc.clone();
    let thinking_for_keepalive = thinking.clone();
    let keepalive_handle = tokio::spawn(async move {
        run_keepalive_loop(session_for_keepalive, thinking_for_keepalive).await;
    });

    // Key refresh loop
    let session_for_events = session_arc.clone();
    let transport_event_handle = tokio::spawn(async move {
        run_key_refresh_loop(session_for_events).await;
    });

    // SIGWINCH handler — resize PTY when desktop terminal is resized.
    // Respects mobile priority window: if mobile resized recently, skip desktop resize.
    #[cfg(unix)]
    let sigwinch_handle = {
        let pty_for_resize = pty_writer.clone();
        let pty_size_for_sigwinch = pty_size.clone();
        let session_for_sigwinch = session_arc.clone();
        let vt_for_sigwinch = vt_parser.clone();
        let mobile_activity_for_sigwinch = last_mobile_activity.clone();
        tokio::spawn(async move {
            let mut sig = tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::window_change(),
            )
            .expect("failed to register SIGWINCH");

            loop {
                sig.recv().await;
                // Skip resize if mobile recently took control
                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                let last_mobile_secs = mobile_activity_for_sigwinch.load(Ordering::Relaxed);
                if last_mobile_secs > 0 && (now_secs - last_mobile_secs) <= MOBILE_SIZE_PRIORITY_SECS {
                    debug!("[AGENT] SIGWINCH: skipped (mobile priority window)");
                    continue;
                }

                let (cols, rows) = terminal::size().unwrap_or((80, 24));
                pty_for_resize.lock().await.resize(cols, rows).ok();
                pty_size_for_sigwinch.store(
                    ((cols as u32) << 16) | (rows as u32),
                    Ordering::Relaxed,
                );
                vt_for_sigwinch.lock().await.set_size(rows, cols);
                session_for_sigwinch.send_terminal_resized(cols, rows).await.ok();
                debug!("[AGENT] SIGWINCH: resized PTY to {cols}x{rows}");
            }
        })
    };

    // 10. Start JSONL file watcher for Claude session files
    let (watcher_tx, mut watcher_rx) = tokio::sync::mpsc::channel::<WatcherEvent>(32);
    let watcher_handle = if config.session_type == SessionType::Claude {
        Some(session_watcher::start_claude_watcher(
            config.working_dir.clone(),
            watcher_tx.clone(),
            config.title_file.clone(),
        ))
    } else {
        None
    };

    // PTY spinner monitor — detects thinking state from spinner characters
    // Spinner found → ThinkingStarted immediately, no spinner for 1s → ThinkingStopped
    let spinner_monitor_handle = tokio::spawn({
        let watcher_tx = watcher_tx;
        async move {
            let mut spinner_rx = spinner_rx;
            let mut is_pty_thinking = false;
            let idle_delay = std::time::Duration::from_secs(1);

            loop {
                match tokio::time::timeout(idle_delay, spinner_rx.recv()).await {
                    Ok(Some(())) => {
                        if !is_pty_thinking {
                            is_pty_thinking = true;
                            watcher_tx.send(WatcherEvent::ThinkingStarted).await.ok();
                        }
                    }
                    Ok(None) => break, // Channel closed (PTY exited)
                    Err(_) => {
                        // Timeout — no spinner for 1s
                        if is_pty_thinking {
                            is_pty_thinking = false;
                            watcher_tx.send(WatcherEvent::ThinkingStopped).await.ok();
                        }
                    }
                }
            }
        }
    });

    // Shared todo list — updated by TodoUpdate events, read by PushNotifier
    let shared_todos: Arc<Mutex<Vec<TodoItem>>> = Arc::new(Mutex::new(Vec::new()));

    // 11. Event processor: handles watcher events → push + Live Activity
    let push_client_for_events = ctx.push_client.clone();
    let session_id_for_events = session.id.clone();
    let desktop_tid_for_events = global_opts.desktop_terminal_id.clone();
    let session_type_for_events = config.session_type;
    let working_dir_for_events = config.working_dir.clone();
    let global_opts_for_events = global_opts.clone();
    let thinking_for_events = thinking.clone();
    let prompt_start_for_events = prompt_start.clone();
    let session_for_push = session_arc.clone();
    let todos_for_events = shared_todos.clone();
    let event_processor_handle = tokio::spawn(async move {
        let push_client_for_live_activity = push_client_for_events.clone();
        let mut push_notifier = push_client_for_events.map(|pc| {
            let mut notifier = PushNotifier::new(pc, session_id_for_events.clone());
            // Share mobile activity tracker with RPC handler
            notifier.last_mobile_activity = last_mobile_activity.clone();
            notifier
        });
        let waiting_for_permission = waiting_for_permission.clone();
        let desktop_bubbles_enabled = desktop_bubbles_enabled;
        let todos = todos_for_events;

        // Track current session name for push notifications
        let mut session_name = String::from("Agent Session");

        // 500ms tick for flushing debounced push notifications
        let mut flush_interval = tokio::time::interval(std::time::Duration::from_millis(500));
        flush_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let event = tokio::select! {
                ev = watcher_rx.recv() => match ev {
                    Some(e) => e,
                    None => break,
                },
                _ = flush_interval.tick() => {
                    // Try to flush any pending debounced notification
                    if let Some(ref mut notifier) = push_notifier {
                        if let Err(e) = notifier.try_flush(&waiting_for_permission, &todos).await {
                            debug!("[AGENT] push flush error: {e}");
                        }
                    }
                    continue;
                },
            };
            match event {
                WatcherEvent::SessionIdDetected(agent_sid) => {
                    debug!("[AGENT] detected session ID: {agent_sid}");
                    if let Some(ref tid) = desktop_tid_for_events {
                        desktop_session::update_agent_session_id(
                            tid,
                            session_type_for_events.as_str(),
                            &agent_sid,
                            Some(&session_id_for_events),
                        )
                        .ok();
                    }
                }
                WatcherEvent::TitleDetected(title) => {
                    debug!("[AGENT] title detected: {title}");
                    session_name = title.clone();

                    // Update relay metadata with summary
                    let mut meta = build_metadata(
                        session_type_for_events,
                        &working_dir_for_events,
                        &global_opts_for_events,
                        None,
                    );
                    meta["summary"] = serde_json::json!({
                        "text": title,
                        "updatedAt": chrono::Utc::now().timestamp_millis(),
                    });
                    session_for_push.update_metadata(&meta).await.ok();

                    // Update desktop session file
                    if let Some(ref tid) = desktop_tid_for_events {
                        desktop_session::update_title(
                            tid,
                            &session_name,
                            Some(&session_id_for_events),
                        )
                        .ok();
                    }
                }
                WatcherEvent::ThinkingStarted => {
                    *thinking_for_events.lock().await = true;
                    *prompt_start_for_events.lock().await = Some(std::time::Instant::now());
                    debug!("[AGENT] thinking started");
                    emit_thinking_state(
                        &waiting_for_permission,
                        true,
                        desktop_bubbles_enabled,
                    );

                    // Cancel any pending "prompt finished" notification — tool chain still active
                    if let Some(ref mut notifier) = push_notifier {
                        notifier.cancel();
                    }

                    // Update agentState so mobile can see thinking indicator
                    session_for_push
                        .update_agent_state(&serde_json::json!({
                            "thinking": true,
                            "thinkingAt": chrono::Utc::now().timestamp_millis(),
                        }))
                        .await
                        .ok();

                    // Send task_started message via Socket.IO
                    let now = chrono::Utc::now();
                    session_for_push
                        .send_message(&serde_json::json!({
                            "role": "agent",
                            "content": {
                                "type": "output",
                                "data": {
                                    "type": "task_started",
                                    "uuid": format!("thinking-{}", now.timestamp_millis()),
                                    "timestamp": now.to_rfc3339(),
                                }
                            },
                            "meta": { "sentFrom": "cli" }
                        }))
                        .await
                        .ok();
                }
                WatcherEvent::ThinkingStopped => {
                    *thinking_for_events.lock().await = false;
                    debug!("[AGENT] thinking stopped");
                    emit_thinking_state(
                        &waiting_for_permission,
                        false,
                        desktop_bubbles_enabled,
                    );

                    // Update agentState
                    session_for_push
                        .update_agent_state(&serde_json::json!({
                            "thinking": false,
                            "thinkingAt": chrono::Utc::now().timestamp_millis(),
                        }))
                        .await
                        .ok();

                    // Send task_complete message via Socket.IO
                    let now = chrono::Utc::now();
                    session_for_push
                        .send_message(&serde_json::json!({
                            "role": "agent",
                            "content": {
                                "type": "output",
                                "data": {
                                    "type": "task_complete",
                                    "uuid": format!("complete-{}", now.timestamp_millis()),
                                    "timestamp": now.to_rfc3339(),
                                }
                            },
                            "meta": { "sentFrom": "cli" }
                        }))
                        .await
                        .ok();

                    // Schedule "Prompt finished" push notification with 2s debounce.
                    // If thinking resumes within 2s (tool chain), it will be cancelled.
                    // After 2s, try_flush checks all conditions before sending.
                    let start = *prompt_start_for_events.lock().await;
                    if let Some(ref mut notifier) = push_notifier {
                        notifier.schedule(start, session_name.clone());
                    }

                    *prompt_start_for_events.lock().await = None;
                }
                WatcherEvent::TodoUpdate(new_todos) => {
                    debug!(
                        "[AGENT] todo update: {} tasks",
                        new_todos.len()
                    );

                    // Update shared todo list for push notification condition checks
                    *todos.lock().await = new_todos.clone();

                    // 1. Send synthesized TodoWrite message via Socket.IO
                    //    so the mobile app can see tasks and start Live Activity
                    let todo_items: Vec<serde_json::Value> = new_todos
                        .iter()
                        .map(|t| {
                            serde_json::json!({
                                "content": t.content,
                                "status": t.status,
                                "id": t.id,
                            })
                        })
                        .collect();

                    let now = chrono::Utc::now();
                    let synthesized_message = serde_json::json!({
                        "role": "agent",
                        "content": {
                            "type": "output",
                            "data": {
                                "type": "assistant",
                                "uuid": format!("synthesized-todo-{}", now.timestamp_millis()),
                                "timestamp": now.to_rfc3339(),
                                "isSynthesized": true,
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "type": "tool_use",
                                        "id": format!("synth-todo-{}", now.timestamp_millis()),
                                        "name": "TodoWrite",
                                        "input": {
                                            "todos": todo_items,
                                        }
                                    }]
                                }
                            }
                        },
                        "meta": {
                            "sentFrom": "cli",
                        }
                    });

                    match session_for_push.send_message(&synthesized_message).await {
                        Ok(_) => debug!("[AGENT] sent TodoWrite message to mobile"),
                        Err(e) => debug!("[AGENT] failed to send TodoWrite message: {e}"),
                    }

                    // 2. Update Live Activity via push notification
                    if let Some(ref push_client) = push_client_for_live_activity {
                        match push_client
                            .update_live_activity(
                                &session_id_for_events,
                                &session_name,
                                &new_todos,
                            )
                            .await
                        {
                            Ok(_) => debug!("[AGENT] live activity push sent"),
                            Err(e) => debug!("[AGENT] live activity push failed: {e}"),
                        }
                    }
                }
            }
        }
    });

    // Wait for PTY to exit OR Ctrl+C shutdown request.
    let mut output_handle = output_handle;
    let interrupted = tokio::select! {
        _ = &mut output_handle => false,
        _ = async {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        } => true,
    };

    if interrupted {
        debug!("[AGENT] interrupt requested, killing PTY");
        // Stop stdin tasks first so they can't hold the PTY mutex while we're trying to kill.
        if let Some(h) = &stdin_processor_handle {
            h.abort();
        }
        if let Some(h) = &stdin_handle {
            h.abort();
        }
        if let Ok(mut pty) = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            pty_writer.lock(),
        )
        .await
        {
            pty.kill();
        } else {
            debug!("[AGENT] timed out acquiring PTY lock during interrupt");
        }
        output_handle.abort();
    }

    // Cleanup spawned tasks
    sender_handle.abort();
    keepalive_handle.abort();
    transport_event_handle.abort();
    event_processor_handle.abort();
    spinner_monitor_handle.abort();
    ctrl_c_handle.abort();
    #[cfg(unix)]
    sigwinch_handle.abort();
    if let Some(h) = win_resize_handle {
        h.abort();
    }
    if let Some(h) = watcher_handle {
        h.abort();
    }
    if let Some(h) = stdin_handle {
        h.abort();
    }
    if let Some(h) = stdin_processor_handle {
        h.abort();
    }

    // Clean up MCP title file
    if let Some(ref tf) = config.title_file {
        std::fs::remove_file(tf).ok();
    }

    // Restore terminal
    if config.interactive {
        terminal::disable_raw_mode().ok();
    }

    // Best-effort cleanup with a timeout — don't hang if child or network is stuck
    let cleanup_result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let (exit_code, signal) = pty_writer.lock().await.wait().unwrap_or((None, None));

        // Notify relay
        session_arc
            .send_terminal_exit(exit_code.map(|c| c as i32), signal.map(|s| s as i32))
            .await
            .ok();

        // Send push notification on session end if ran > 30s
        if session_start.elapsed() > std::time::Duration::from_secs(30) {
            if let Some(ref push_client) = ctx.push_client {
                push_client
                    .send_to_all_devices(
                        "Session Ended",
                        &format!(
                            "{} session ended (exit code: {})",
                            config.session_type,
                            exit_code.unwrap_or(0)
                        ),
                        None,
                        Some(&session.id),
                    )
                    .await
                    .ok();
            }
        }

        // Update end metadata
        let end_metadata = build_end_metadata(
            config.session_type,
            &config.working_dir,
            global_opts,
            config.extra_metadata.as_ref(),
        );
        session_arc.update_metadata(&end_metadata).await.ok();
        session_arc.send_session_end().await.ok();
        session_arc.disconnect().await.ok();
    })
    .await;

    if cleanup_result.is_err() {
        debug!("[AGENT] Cleanup timed out, exiting anyway");
    }

    // Force exit — the blocking stdin reader thread can't be interrupted on Windows
    // and will prevent the tokio runtime from shutting down.
    info!("[AGENT] forcing process exit");
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::thread::sleep(std::time::Duration::from_millis(25));
    std::process::exit(0);
}
