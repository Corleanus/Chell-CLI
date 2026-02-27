//! `chell terminal` command — interactive terminal session.
//!
//! Spawns a PTY shell and streams output to the relay. Now uses shared infrastructure
//! for credential loading, metadata, keepalive, key refresh, push notifications, and
//! desktop session management.

use anyhow::{Context, Result};
use base64::{engine::general_purpose, Engine};
use chell_relay::session::SessionClient;
use chell_relay::ssh_server::{SshSession, TerminalSshServer, TerminalWriter};
use chell_relay::ws_stream::WebSocketStream;
use chell_terminal::pty::resolve_shell;
#[cfg(windows)]
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
#[allow(unused_imports)]
use crossterm::terminal;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::desktop_session;
use super::shared::{
    build_end_metadata, build_metadata, run_keepalive_loop, run_key_refresh_loop, GlobalOpts,
    PtyWriter, SessionContext, SessionType,
};

#[cfg(not(windows))]
const MOBILE_SIZE_PRIORITY_SECS: i64 = 2;
const TERMINAL_REPLAY_MAX_CHUNKS: usize = 6000;
const TERMINAL_REPLAY_MAX_B64_BYTES: usize = 8_000_000;
const TERMINAL_ATTACH_MAX_CHUNKS: usize = 400;
const TERMINAL_ATTACH_MAX_B64_BYTES: usize = 500_000;

#[derive(Clone)]
struct TerminalReplayChunk {
    seq: u64,
    data_base64: String,
}

struct TerminalReplayBuffer {
    next_seq: u64,
    total_b64_bytes: usize,
    chunks: VecDeque<TerminalReplayChunk>,
}

impl TerminalReplayBuffer {
    fn new() -> Self {
        Self {
            next_seq: 1,
            total_b64_bytes: 0,
            chunks: VecDeque::new(),
        }
    }

    fn push(&mut self, data_base64: String) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.total_b64_bytes = self.total_b64_bytes.saturating_add(data_base64.len());
        self.chunks.push_back(TerminalReplayChunk { seq, data_base64 });
        self.trim();
        seq
    }

    fn latest_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    fn replay_after(
        &self,
        after_seq: u64,
        max_chunks: usize,
        max_b64_bytes: usize,
    ) -> (u64, bool, Vec<TerminalReplayChunk>) {
        let latest_seq = self.latest_seq();
        if self.chunks.is_empty() {
            return (latest_seq, false, Vec::new());
        }

        let oldest_seq = self.chunks.front().map(|c| c.seq).unwrap_or(0);
        let mut truncated = after_seq > 0 && after_seq.saturating_add(1) < oldest_seq;
        let mut out = Vec::new();
        let mut used_bytes = 0usize;

        for chunk in self.chunks.iter() {
            if chunk.seq <= after_seq {
                continue;
            }
            let chunk_len = chunk.data_base64.len();
            if out.len() >= max_chunks || used_bytes.saturating_add(chunk_len) > max_b64_bytes {
                truncated = true;
                break;
            }
            used_bytes = used_bytes.saturating_add(chunk_len);
            out.push(chunk.clone());
        }

        (latest_seq, truncated, out)
    }

    fn trim(&mut self) {
        while self.chunks.len() > TERMINAL_REPLAY_MAX_CHUNKS
            || self.total_b64_bytes > TERMINAL_REPLAY_MAX_B64_BYTES
        {
            if let Some(front) = self.chunks.pop_front() {
                self.total_b64_bytes = self.total_b64_bytes.saturating_sub(front.data_base64.len());
            } else {
                break;
            }
        }
    }
}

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

pub async fn run(
    shell_flag: Option<String>,
    dir_flag: Option<String>,
    resume_id: Option<String>,
    global_opts: &GlobalOpts,
) -> Result<()> {
    // Load credentials via shared infrastructure
    let ctx = SessionContext::load().await?;

    let shell = resolve_shell(shell_flag.as_deref());
    let working_dir = dir_flag.unwrap_or_else(|| {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .to_string_lossy()
            .to_string()
    });

    // Build session metadata using shared builder
    let metadata = build_metadata(
        SessionType::Terminal,
        &working_dir,
        global_opts,
        Some(&serde_json::json!({ "shell": shell })),
    );

    // Create or resume session
    let session = if let Some(ref sid) = resume_id {
        info!("Resuming session: {sid}");
        match ctx.client.get_session(sid).await? {
            Some(s) => s,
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

    debug!("[TERMINAL] session: {}", session.id);

    // Write desktop session file if launched from desktop
    if let Some(ref terminal_id) = global_opts.desktop_terminal_id {
        let ds = desktop_session::DesktopSession {
            chell_session_id: session.id.clone(),
            claude_session_id: None,
            codex_session_id: None,
            gemini_session_id: None,
            title: None,
            created_at: chrono::Utc::now().timestamp_millis(),
            updated_at: None,
        };
        desktop_session::write(terminal_id, &ds).ok();
    }

    // Create session client with Socket.IO transport
    let session_client = SessionClient::new(ctx.relay_config, &ctx.credentials, session.clone());

    // Connect to relay
    info!("Connecting to server...");
    session_client.connect().await?;
    info!("Connected to server");

    // Start automatic reconnection loop
    session_client.start_reconnect_loop();

    // Update metadata
    session_client.update_metadata(&metadata).await.ok();

    info!(session_id = %session.id, shell = %shell, directory = %working_dir, "Terminal session started");

    // Get terminal size
    let (cols, rows) = terminal::size().unwrap_or((80, 24));

    // Spawn PTY
    let pty = chell_terminal::pty::PtyHandle::spawn(
        &shell,
        &working_dir,
        cols,
        rows,
        &session.id,
        "terminal",
        vec![],
        vec![],
    )
    .context("failed to spawn PTY")?;

    let pty = PtyWriter(pty);

    // Get a reader for the output thread
    let mut pty_reader = pty.clone_reader().context("failed to clone PTY reader")?;

    // Wrap PTY for sharing across tasks and RPC handlers
    let pty_writer: Arc<Mutex<Box<dyn TerminalWriter>>> = Arc::new(Mutex::new(Box::new(pty)));

    // Shared PTY size — updated by RPC resize handler, read by stdin handler.
    let pty_size = Arc::new(AtomicU32::new(((cols as u32) << 16) | (rows as u32)));
    let last_mobile_activity = Arc::new(AtomicI64::new(0));
    let replay_buffer = Arc::new(Mutex::new(TerminalReplayBuffer::new()));

    // Brief pause for server auth (reduced from 1s)
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Check server capabilities for SSH terminal support
    let ssh_supported = {
        let rest = session_client.rest.lock().await;
        match rest.fetch_capabilities().await {
            Ok(caps) => {
                debug!("[TERMINAL] capabilities: ssh_terminal={}", caps.ssh_terminal);
                caps.ssh_terminal
            }
            Err(e) => {
                debug!("[TERMINAL] capabilities check failed (falling back to v1): {e}");
                false
            }
        }
    };

    // Start SSH-over-WebSocket if supported
    let ssh_session: Option<Arc<SshSession>> = if ssh_supported {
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
        debug!("[TERMINAL] connecting SSH WebSocket to /v1/terminal/{}/ssh", session.id);

        // Configure WebSocket with larger buffers and TCP_NODELAY for lower latency
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
            max_message_size: Some(16 * 1024 * 1024), // 16MB
            max_frame_size: Some(4 * 1024 * 1024),    // 4MB
            ..Default::default()
        };

        match tokio_tungstenite::connect_async_with_config(
            &ssh_ws_url,
            Some(config),
            true, // disable_nagle = true → TCP_NODELAY for lower latency
        ).await {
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
                        info!("[TERMINAL] SSH transport established");
                        Some(Arc::new(session))
                    }
                    Err(e) => {
                        warn!("[TERMINAL] SSH server start failed, falling back to v1: {e}");
                        None
                    }
                }
            }
            Err(e) => {
                warn!("[TERMINAL] SSH WebSocket connect failed, falling back to v1: {e}");
                None
            }
        }
    } else {
        None
    };

    // Register RPC handlers — always register as fallback, even when SSH is active.
    // Mobile may still use Socket.IO until the SSH bridge is confirmed working.
    {
        let pty_for_stdin_rpc = pty_writer.clone();
        #[cfg(not(windows))]
        let pty_size_for_stdin_rpc = pty_size.clone();
        let mobile_activity_for_stdin = last_mobile_activity.clone();
        session_client
            .register_rpc_handler("terminal:stdin", move |params| {
                let pty = pty_for_stdin_rpc.clone();
                #[cfg(not(windows))]
                let pty_size = pty_size_for_stdin_rpc.clone();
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
                        #[cfg(not(windows))]
                        let cols = params.get("cols").and_then(|v| v.as_u64()).map(|v| v as u16);
                        #[cfg(not(windows))]
                        let rows = params.get("rows").and_then(|v| v.as_u64()).map(|v| v as u16);

                        let mut pty = pty.lock().await;
                        // On Windows, ignore mobile resize requests - stream full terminal instead
                        #[cfg(not(windows))]
                        if let (Some(cols), Some(rows)) = (cols, rows) {
                            let packed = pty_size.load(Ordering::Relaxed);
                            let current_cols = (packed >> 16) as u16;
                            let current_rows = (packed & 0xFFFF) as u16;
                            if cols > 0
                                && rows > 0
                                && (cols != current_cols || rows != current_rows)
                            {
                                let _ = pty.resize(cols, rows);
                                pty_size.store(
                                    ((cols as u32) << 16) | (rows as u32),
                                    Ordering::Relaxed,
                                );
                            }
                        }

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
            let mobile_activity_for_resize = last_mobile_activity.clone();
            session_client
                .register_rpc_handler("terminal:resize", move |params| {
                    let pty = pty_for_resize_rpc.clone();
                    let size = pty_size_for_resize.clone();
                    let mobile_ts = mobile_activity_for_resize.clone();
                    async move {
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as i64;
                        mobile_ts.store(now_secs, Ordering::Relaxed);

                        let cols = params
                            .get("cols")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(80) as u16;
                        let rows = params
                            .get("rows")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(24) as u16;
                        let _ = pty.lock().await.resize(cols, rows);
                        size.store(((cols as u32) << 16) | (rows as u32), Ordering::Relaxed);
                        serde_json::json!({"ok": true})
                    }
                })
                .await
                .ok();
        }
        #[cfg(windows)]
        {
            // No-op resize handler for Windows - just acknowledge the request
            session_client
                .register_rpc_handler("terminal:resize", move |_params| {
                    async move { serde_json::json!({"ok": true}) }
                })
                .await
                .ok();
        }

        let pty_for_close_rpc = pty_writer.clone();
        session_client
            .register_rpc_handler("terminal:close", move |_params| {
                let pty = pty_for_close_rpc.clone();
                async move {
                    pty.lock().await.kill();
                    serde_json::json!({"ok": true})
                }
            })
            .await
            .ok();
    }

    // terminal:attach stays on Socket.IO regardless of transport
    let replay_for_attach = replay_buffer.clone();
    let pty_size_for_attach = pty_size.clone();
    session_client
        .register_rpc_handler("terminal:attach", move |params| {
            let replay = replay_for_attach.clone();
            let pty_size = pty_size_for_attach.clone();
            async move {
                let after_seq = params
                    .get("afterSeq")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let (latest_seq, truncated, chunks) = {
                    let replay = replay.lock().await;
                    replay.replay_after(
                        after_seq,
                        TERMINAL_ATTACH_MAX_CHUNKS,
                        TERMINAL_ATTACH_MAX_B64_BYTES,
                    )
                };
                let packed = pty_size.load(Ordering::Relaxed);
                let cols = (packed >> 16) as u16;
                let rows = (packed & 0xFFFF) as u16;
                serde_json::json!({
                    "ok": true,
                    "latestSeq": latest_seq,
                    "truncated": truncated,
                    "cols": cols,
                    "rows": rows,
                    "chunks": chunks.into_iter().map(|c| {
                        serde_json::json!({
                            "seq": c.seq,
                            "dataBase64": c.data_base64,
                        })
                    }).collect::<Vec<serde_json::Value>>()
                })
            }
        })
        .await
        .ok();

    // session:rename RPC handler
    let session_arc = Arc::new(session_client);
    let session_for_rename = session_arc.clone();
    let relay_session_id_for_rename = session.id.clone();
    let desktop_tid_for_rename = global_opts.desktop_terminal_id.clone();
    let working_dir_for_rename = working_dir.clone();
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
                        SessionType::Terminal,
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
                    debug!("[TERMINAL] session renamed to: {name}");
                }
                serde_json::json!({"ok": true})
            }
        })
        .await
        .ok();

    // Set up raw mode for local stdin
    terminal::enable_raw_mode().context("failed to enable raw mode")?;

    let session_start = std::time::Instant::now();
    let thinking = Arc::new(Mutex::new(false));

    // Channel for PTY output — sized for interactive streaming (Claude Code TUI)
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel::<(u64, String, Vec<u8>)>(512);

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

            let mut sent_via_ssh = false;
            if let Some(ref ssh) = ssh_for_output {
                // SSH path: send raw bytes through SSH channel
                match ssh.send_data(&raw).await {
                    Ok(true) => sent_via_ssh = true,
                    Ok(false) => {} // No channels open, fall back to Socket.IO
                    Err(e) => warn!("[TERMINAL] SSH data send failed: {e}"),
                }
            }
            // Fall back to Socket.IO if SSH not available or no channels open
            if !sent_via_ssh {
                if let Err(e) = session_for_output.send_terminal_output(&b64, Some(seq)).await {
                    warn!("[TERMINAL] failed to forward terminal-output seq={seq}: {e}");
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

    // Blocking PTY reader
    let replay_for_output = replay_buffer.clone();
    let output_handle = tokio::task::spawn_blocking(move || {
        let mut buf = [0u8; 8192];
        loop {
            match pty_reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let data = &buf[..n];
                    let _ = std::io::stdout().write_all(data);
                    let _ = std::io::stdout().flush();

                    let raw = data.to_vec();
                    let b64 = general_purpose::STANDARD.encode(data);
                    let seq = {
                        let mut replay = replay_for_output.blocking_lock();
                        replay.push(b64.clone())
                    };
                    if output_tx.try_send((seq, b64, raw)).is_err() {
                        // Channel full or closed — log for diagnostics
                        debug!("[PTY] output channel full, dropping frame seq={seq}");
                    }
                }
                Err(e) => {
                    debug!("[PTY] read error: {e}");
                    break;
                }
            }
        }
    });

    // Stdin forwarding uses a channel to avoid block_on() per keystroke.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    // Channel for Windows resize events (crossterm Event::Resize)
    #[cfg(windows)]
    let (resize_tx, mut resize_rx) = tokio::sync::mpsc::channel::<(u16, u16)>(4);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    // Cross-platform Ctrl+C handling.
    // On Windows in raw mode, Ctrl+C may arrive as ETX (0x03) instead of SIGINT.
    let shutdown_for_signal = shutdown_tx.clone();
    let ctrl_c_handle = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            debug!("[TERMINAL] received Ctrl+C signal");
            let _ = shutdown_for_signal.send(true);
        }
    });

    #[cfg(windows)]
    let shutdown_for_stdin_reader = shutdown_tx.clone();
    let stdin_handle = tokio::task::spawn_blocking(move || {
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
                                debug!("[TERMINAL] Ctrl+C key event detected");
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
    #[cfg(not(windows))]
    let mobile_activity_for_stdin_processor = last_mobile_activity.clone();
    let shutdown_for_stdin = shutdown_tx.clone();
    let stdin_processor_handle = tokio::spawn(async move {
        while let Some(data) = stdin_rx.recv().await {
            if cfg!(windows) && data.contains(&0x03) {
                debug!("[TERMINAL] received Ctrl+C byte from stdin on Windows");
                let _ = shutdown_for_stdin.send(true);
                continue;
            }

            // Compare desktop terminal size against PTY's current size.
            // On Windows, always sync to desktop size (no mobile priority check).
            // On other platforms, skip if mobile was recently active.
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
                        session_for_stdin.send_terminal_resized(term_cols, term_rows).await.ok();
                        debug!("[STDIN] resized PTY to {term_cols}x{term_rows}");
                    }
                }
            }
            pty_for_stdin.lock().await.write_stdin(&data).ok();
        }
    });

    // Keepalive loop (using shared infrastructure)
    let session_for_keepalive = session_arc.clone();
    let thinking_for_keepalive = thinking.clone();
    let keepalive_handle = tokio::spawn(async move {
        run_keepalive_loop(session_for_keepalive, thinking_for_keepalive).await;
    });

    // Key refresh loop (using shared infrastructure)
    let session_for_events = session_arc.clone();
    let event_handle = tokio::spawn(async move {
        run_key_refresh_loop(session_for_events).await;
    });

    // SIGWINCH handler — resize PTY when desktop terminal is resized
    #[cfg(unix)]
    let sigwinch_handle = {
        let pty_for_resize = pty_writer.clone();
        let pty_size_for_sigwinch = pty_size.clone();
        let session_for_sigwinch = session_arc.clone();
        tokio::spawn(async move {
            let mut sig = tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::window_change(),
            )
            .expect("failed to register SIGWINCH");

            loop {
                sig.recv().await;
                let (cols, rows) = terminal::size().unwrap_or((80, 24));
                pty_for_resize.lock().await.resize(cols, rows).ok();
                pty_size_for_sigwinch.store(
                    ((cols as u32) << 16) | (rows as u32),
                    Ordering::Relaxed,
                );
                session_for_sigwinch.send_terminal_resized(cols, rows).await.ok();
                debug!("[TERMINAL] SIGWINCH: resized PTY to {cols}x{rows}");
            }
        })
    };

    // Windows resize handler — equivalent of SIGWINCH for Windows.
    // Crossterm fires Event::Resize when the console window is resized.
    // Without this, resize is only detected on the next keystroke, causing
    // ConPTY to reflow its buffer out of sync with the terminal emulator,
    // which results in duplicated lines.
    //
    // On Windows, desktop ALWAYS takes priority - we don't resize for mobile.
    // Mobile app will scale the full terminal output to fit its screen.
    #[cfg(windows)]
    let win_resize_handle = {
        let pty_for_resize = pty_writer.clone();
        let pty_size_for_resize = pty_size.clone();
        let session_for_resize = session_arc.clone();
        tokio::spawn(async move {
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
                    session_for_resize
                        .send_terminal_resized(cols, rows)
                        .await
                        .ok();
                    debug!("[TERMINAL] Windows resize: resized PTY to {cols}x{rows}");
                }
            }
        })
    };

    // Wait for PTY output to finish (shell exited) OR Ctrl+C shutdown request.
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
        debug!("[TERMINAL] interrupt requested, killing PTY");
        // Stop stdin tasks first so they can't hold the PTY mutex while we're trying to kill.
        stdin_processor_handle.abort();
        stdin_handle.abort();
        if let Ok(mut pty) = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            pty_writer.lock(),
        )
        .await
        {
            pty.kill();
        } else {
            debug!("[TERMINAL] timed out acquiring PTY lock during interrupt");
        }
        output_handle.abort();
    }

    // Cleanup spawned tasks
    sender_handle.abort();
    keepalive_handle.abort();
    event_handle.abort();
    ctrl_c_handle.abort();
    stdin_handle.abort();
    stdin_processor_handle.abort();
    #[cfg(unix)]
    sigwinch_handle.abort();
    #[cfg(windows)]
    win_resize_handle.abort();

    // Restore terminal
    terminal::disable_raw_mode().ok();

    // Best-effort cleanup with a timeout — don't hang if child or network is stuck
    let cleanup_result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let (exit_code, signal) = pty_writer.lock().await.wait().unwrap_or((None, None));

        session_arc
            .send_terminal_exit(exit_code.map(|c| c as i32), signal.map(|s| s as i32))
            .await
            .ok();

        if session_start.elapsed() > std::time::Duration::from_secs(30) {
            if let Some(ref push_client) = ctx.push_client {
                push_client
                    .send_to_all_devices(
                        "Terminal Session Ended",
                        &format!("Exit code: {}", exit_code.unwrap_or(0)),
                        None,
                        Some(&session.id),
                    )
                    .await
                    .ok();
            }
        }

        let end_metadata = build_end_metadata(
            SessionType::Terminal,
            &working_dir,
            global_opts,
            Some(&serde_json::json!({ "shell": shell })),
        );
        session_arc.update_metadata(&end_metadata).await.ok();
        session_arc.send_session_end().await.ok();
        session_arc.disconnect().await.ok();

        info!(exit_code = exit_code.unwrap_or(0), "Terminal session ended");
    })
    .await;

    if cleanup_result.is_err() {
        debug!("[TERMINAL] Cleanup timed out, exiting anyway");
    }

    // Force exit — the blocking stdin reader thread can't be interrupted on Windows
    // and will prevent the tokio runtime from shutting down.
    info!("[TERMINAL] forcing process exit");
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::thread::sleep(std::time::Duration::from_millis(25));
    std::process::exit(0);
}
