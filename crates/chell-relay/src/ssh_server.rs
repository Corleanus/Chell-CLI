//! SSH server for terminal transport.
//!
//! The CLI acts as the SSH **server** (it owns the PTY). The relay connects as
//! an SSH client to access the terminal on behalf of mobile viewers. SSH
//! protocol bytes flow over a WebSocket (the CLI connects outbound for NAT
//! traversal, but SSH roles are independent of connection direction).
//!
//! Authentication is trivial: the WebSocket is already TLS-encrypted and
//! token-authenticated, so we accept any password.

use crate::ws_stream::WebSocketStream;
use russh::server::{self, Auth, Msg, Session};
use russh::{Channel, ChannelId, CryptoVec};
use russh_keys::PrivateKey;
use std::collections::HashMap;
#[cfg(not(windows))]
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
#[cfg(windows)]
use std::sync::atomic::{AtomicI64, AtomicU32};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::debug;

/// Trait for terminal PTY operations needed by the SSH server.
/// Implemented by `PtyHandle` in `chell-terminal`.
pub trait TerminalWriter: Send {
    fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()>;
    fn kill(&mut self);
    fn wait(&mut self) -> anyhow::Result<(Option<u32>, Option<u32>)>;
}

/// Shared state for the SSH server handler.
struct ServerState {
    pty_writer: Arc<Mutex<Box<dyn TerminalWriter>>>,
    #[cfg(not(windows))]
    pty_size: Arc<AtomicU32>,
    #[cfg(not(windows))]
    last_mobile_activity: Arc<AtomicI64>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

/// SSH server handler implementing `russh::server::Handler`.
pub struct TerminalSshServer {
    state: Arc<Mutex<ServerState>>,
}

impl TerminalSshServer {
    /// Start the SSH server over a WebSocket stream.
    ///
    /// This spawns the SSH server event loop and returns a handle to the SSH
    /// session. PTY stdout is written to the SSH channel by the caller
    /// (via the returned `SshSession`).
    pub async fn start(
        ws_stream: WebSocketStream,
        pty_writer: Arc<Mutex<Box<dyn TerminalWriter>>>,
        #[cfg(not(windows))] pty_size: Arc<AtomicU32>,
        #[cfg(windows)] _pty_size: Arc<AtomicU32>,
        #[cfg(not(windows))] last_mobile_activity: Arc<AtomicI64>,
        #[cfg(windows)] _last_mobile_activity: Arc<AtomicI64>,
    ) -> anyhow::Result<SshSession> {
        // Generate ephemeral ed25519 host key
        let mut rng = rand::thread_rng();
        let key = PrivateKey::random(&mut rng, russh_keys::Algorithm::Ed25519)
            .map_err(|e| anyhow::anyhow!("failed to generate ed25519 key: {e}"))?;

        let config = Arc::new(russh::server::Config {
            keys: vec![key],
            // Increase window and packet size for better terminal streaming throughput
            window_size: 8 * 1024 * 1024,      // 8MB window (default is typically 2MB)
            maximum_packet_size: 256 * 1024,   // 256KB packets (default is 32KB)
            ..Default::default()
        });

        let state = Arc::new(Mutex::new(ServerState {
            pty_writer,
            #[cfg(not(windows))]
            pty_size,
            #[cfg(not(windows))]
            last_mobile_activity,
            channels: HashMap::new(),
        }));

        let handler = TerminalSshServer {
            state: state.clone(),
        };

        // Run the SSH server over the WebSocket byte stream.
        // `russh::server::run_stream` takes ownership of the handler and stream.
        let session = russh::server::run_stream(config, ws_stream, handler)
            .await
            .map_err(|e| anyhow::anyhow!("SSH server handshake failed: {e}"))?;

        Ok(SshSession {
            handle: session.handle(),
            state,
        })
    }
}

/// Handle to a running SSH session.
/// Used by the PTY output loop to write stdout to the SSH channel.
pub struct SshSession {
    handle: server::Handle,
    state: Arc<Mutex<ServerState>>,
}

impl SshSession {
    /// Write PTY stdout data to all open SSH channels.
    /// Returns true if data was sent to at least one channel, false if no channels open.
    pub async fn send_data(&self, data: &[u8]) -> anyhow::Result<bool> {
        let lock_start = std::time::Instant::now();
        let state = self.state.lock().await;
        let lock_time = lock_start.elapsed();

        let channel_count = state.channels.len();
        if channel_count == 0 {
            // No channels open - caller should fall back to Socket.IO
            return Ok(false);
        }

        for (&channel_id, _) in &state.channels {
            let send_start = std::time::Instant::now();
            let cv = CryptoVec::from_slice(data);
            debug!("[SSH] sending {} bytes to channel {:?}", data.len(), channel_id);
            self.handle
                .data(channel_id, cv)
                .await
                .map_err(|e| anyhow::anyhow!("SSH data send failed: {e:?}"))?;

            let send_time = send_start.elapsed();
            debug!(
                "[SSH] sent {} bytes in {}ms",
                data.len(), send_time.as_millis()
            );
        }
        Ok(true)
    }

    /// Notify channels that the PTY has exited.
    pub async fn send_eof(&self) {
        let state = self.state.lock().await;
        for (&channel_id, _) in &state.channels {
            let _ = self.handle.eof(channel_id).await;
            let _ = self.handle.close(channel_id).await;
        }
    }

    /// Check if there are any open channels.
    pub async fn has_channels(&self) -> bool {
        !self.state.lock().await.channels.is_empty()
    }
}

#[async_trait::async_trait]
impl server::Handler for TerminalSshServer {
    type Error = anyhow::Error;

    /// Accept any password — the WebSocket is already authenticated.
    async fn auth_password(
        &mut self,
        _user: &str,
        _password: &str,
    ) -> Result<Auth, Self::Error> {
        debug!("[SSH] auth_password: accepted (WebSocket already authenticated)");
        Ok(Auth::Accept)
    }

    /// Accept session channel open requests.
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        debug!("[SSH] channel_open_session: id={}", channel.id());
        self.state
            .lock()
            .await
            .channels
            .insert(channel.id(), channel);
        Ok(true)
    }

    /// Handle stdin data from the relay (SSH client → CLI PTY).
    async fn data(
        &mut self,
        _channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let state = self.state.lock().await;

        // Update mobile activity timestamp (non-Windows only, for resize priority)
        #[cfg(not(windows))]
        {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            state.last_mobile_activity.store(now_secs, Ordering::Relaxed);
        }

        // Write to PTY
        let mut writer = state.pty_writer.lock().await;
        writer.write_stdin(data).ok();
        drop(writer);
        drop(state);
        Ok(())
    }

    /// Handle window-change (resize) requests from the relay.
    /// On Windows, we ignore these - desktop always keeps its native size
    /// and mobile scales the full terminal output to fit.
    async fn window_change_request(
        &mut self,
        _channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cols = col_width as u16;
        let rows = row_height as u16;
        debug!("[SSH] window_change_request: {cols}x{rows}");

        // On Windows, ignore mobile resize requests - stream full terminal instead
        #[cfg(windows)]
        {
            let _ = (cols, rows); // suppress unused warnings
            return Ok(());
        }

        #[cfg(not(windows))]
        {
            let state = self.state.lock().await;

            // Update mobile activity timestamp
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            state.last_mobile_activity.store(now_secs, Ordering::Relaxed);

            if cols > 0 && rows > 0 {
                let writer = state.pty_writer.lock().await;
                writer.resize(cols, rows).ok();
                drop(writer);
                state
                    .pty_size
                    .store(((cols as u32) << 16) | (rows as u32), Ordering::Relaxed);
            }
            Ok(())
        }
    }

    /// Handle channel EOF (relay is done sending).
    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        debug!("[SSH] channel_eof: {channel:?}");
        Ok(())
    }

    /// Handle channel close — remove from tracked channels.
    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        debug!("[SSH] channel_close: {channel:?}");
        self.state.lock().await.channels.remove(&channel);
        Ok(())
    }

    /// Handle shell request — this is when the relay requests a shell session.
    /// We must explicitly send channel_success for the ssh2 client's shell() callback to fire.
    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        debug!("[SSH] shell_request on channel {channel:?}");
        session.channel_success(channel)?;
        Ok(())
    }

    /// Handle PTY request from relay — we already have a PTY, just acknowledge.
    /// On Windows, we don't apply the requested size - desktop keeps native size.
    /// We must send channel_success for the ssh2 client to proceed with the shell request.
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        debug!(
            "[SSH] pty_request on channel {channel:?}: {col_width}x{row_height}"
        );

        // On Windows, ignore mobile resize requests - stream full terminal instead
        #[cfg(windows)]
        {
            let _ = (col_width, row_height); // suppress unused warnings
            session.channel_success(channel)?;
            return Ok(());
        }

        // Apply the requested size to our PTY (non-Windows platforms)
        #[cfg(not(windows))]
        {
            let cols = col_width as u16;
            let rows = row_height as u16;
            if cols > 0 && rows > 0 {
                let state = self.state.lock().await;
                let writer = state.pty_writer.lock().await;
                writer.resize(cols, rows).ok();
                drop(writer);
                state
                    .pty_size
                    .store(((cols as u32) << 16) | (rows as u32), Ordering::Relaxed);
            }
            session.channel_success(channel)?;
            Ok(())
        }
    }

    /// Handle signal from relay.
    async fn signal(
        &mut self,
        _channel: ChannelId,
        signal: russh::Sig,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        debug!("[SSH] signal: {signal:?}");
        // Forward signal to PTY process
        match signal {
            russh::Sig::INT => {
                // Send Ctrl+C to PTY
                let state = self.state.lock().await;
                let mut writer = state.pty_writer.lock().await;
                writer.write_stdin(&[0x03]).ok();
            }
            russh::Sig::KILL | russh::Sig::TERM => {
                let state = self.state.lock().await;
                let mut writer = state.pty_writer.lock().await;
                writer.kill();
            }
            _ => {}
        }
        Ok(())
    }
}
