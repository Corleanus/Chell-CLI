//! Socket.IO transport implemented over raw WebSocket (Engine.IO v4 + Socket.IO v4).
//!
//! Engine.IO packet types: 0=open, 2=ping, 3=pong, 4=message, 6=noop
//! Socket.IO packet types: 0=CONNECT, 2=EVENT, 3=ACK, 4=ERROR
//! A Socket.IO EVENT over Engine.IO: "42" + JSON array e.g. 42["event",{...}]

use crate::config::RelayConfig;
use crate::error::RelayError;
use crate::rpc::RpcHandlerManager;
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex, Notify};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, warn};

/// Events emitted by the transport to the application.
#[derive(Debug, Clone)]
pub enum TransportEvent {
    Connected,
    Disconnected(String),
    Update(serde_json::Value),
    EphemeralKeyChanged,
    /// Decryption failed on an incoming RPC — key may be stale.
    DecryptionFailed,
    Error(String),
}

/// Socket.IO transport client using raw WebSocket.
pub struct TransportClient {
    config: RelayConfig,
    token: String,
    session_id: String,
    key: Arc<Mutex<[u8; 32]>>,
    write_tx: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    event_tx: mpsc::UnboundedSender<TransportEvent>,
    event_rx: Arc<Mutex<mpsc::UnboundedReceiver<TransportEvent>>>,
    rpc_manager: Arc<Mutex<RpcHandlerManager>>,
    connected: Arc<Notify>,
    reconnect_tx: mpsc::UnboundedSender<()>,
    reconnect_rx: Arc<Mutex<mpsc::UnboundedReceiver<()>>>,
}

impl TransportClient {
    pub fn new(config: RelayConfig, token: &str, session_id: &str, key: [u8; 32]) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (reconnect_tx, reconnect_rx) = mpsc::unbounded_channel();

        // Decryption failure channel
        let (decrypt_fail_tx, mut decrypt_fail_rx) = mpsc::unbounded_channel::<()>();
        let mut mgr = RpcHandlerManager::new(session_id.into(), key);
        mgr.set_decrypt_fail_tx(decrypt_fail_tx);

        let event_tx_decrypt = event_tx.clone();
        tokio::spawn(async move {
            while decrypt_fail_rx.recv().await.is_some() {
                let _ = event_tx_decrypt.send(TransportEvent::DecryptionFailed);
            }
        });

        Self {
            config,
            token: token.into(),
            session_id: session_id.into(),
            key: Arc::new(Mutex::new(key)),
            write_tx: Arc::new(Mutex::new(None)),
            event_tx,
            event_rx: Arc::new(Mutex::new(event_rx)),
            rpc_manager: Arc::new(Mutex::new(mgr)),
            connected: Arc::new(Notify::new()),
            reconnect_tx,
            reconnect_rx: Arc::new(Mutex::new(reconnect_rx)),
        }
    }

    pub fn config(&self) -> &RelayConfig {
        &self.config
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn rpc_manager(&self) -> &Arc<Mutex<RpcHandlerManager>> {
        &self.rpc_manager
    }

    pub async fn set_key(&self, key: [u8; 32]) {
        *self.key.lock().await = key;
        self.rpc_manager.lock().await.set_key(key);
    }

    /// Connect to the relay via WebSocket with Engine.IO/Socket.IO protocol.
    pub async fn connect(&self) -> Result<(), RelayError> {
        // Connect directly via WebSocket (websocket-only, no polling fallback)
        let ws_scheme = if self.config.server_url.starts_with("https") {
            "wss"
        } else {
            "ws"
        };
        let host = self
            .config
            .server_url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        let ws_url = format!(
            "{ws_scheme}://{host}/v1/updates/?EIO=4&transport=websocket"
        );
        debug!("WebSocket connecting: {ws_url}");

        let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .map_err(|e| RelayError::SocketIo(format!("websocket connect failed: {e}")))?;

        let (mut ws_write, mut ws_read) = ws_stream.split();

        // Wait for Engine.IO OPEN packet ("0{...}")
        let ping_interval;
        loop {
            match ws_read.next().await {
                Some(Ok(Message::Text(text))) => {
                    if text.starts_with('0') {
                        let json_str = &text[1..];
                        let handshake: serde_json::Value =
                            serde_json::from_str(json_str).unwrap_or_default();
                        ping_interval = handshake["pingInterval"].as_u64().unwrap_or(25000);
                        debug!(
                            "Engine.IO OPEN: sid={}, pingInterval={ping_interval}ms",
                            handshake["sid"].as_str().unwrap_or("?")
                        );
                        break;
                    }
                }
                Some(Err(e)) => {
                    return Err(RelayError::SocketIo(format!("handshake read failed: {e}")));
                }
                None => {
                    return Err(RelayError::SocketIo("connection closed during handshake".into()));
                }
                _ => continue,
            }
        }

        // Send Socket.IO CONNECT with auth: "40{...}"
        let auth = serde_json::json!({
            "token": self.token,
            "clientType": "session-scoped",
            "sessionId": self.session_id,
        });
        let connect_packet = format!("40{}", serde_json::to_string(&auth).unwrap());
        ws_write
            .send(Message::Text(connect_packet.into()))
            .await
            .map_err(|e| RelayError::SocketIo(format!("SIO connect send failed: {e}")))?;

        debug!("Socket.IO CONNECT sent, waiting for ack...");

        // Wait for Socket.IO CONNECT ack ("40{...}") or error ("44{...}")
        loop {
            match ws_read.next().await {
                Some(Ok(Message::Text(text))) => {
                    if text.starts_with("40") {
                        debug!("Socket.IO connected: {text}");
                        break;
                    } else if text.starts_with("44") {
                        let err_body = &text[2..];
                        return Err(RelayError::SocketIo(format!(
                            "server rejected CONNECT: {err_body}"
                        )));
                    } else if text == "2" || text == "3" {
                        // ping/pong during handshake, ignore
                        continue;
                    } else {
                        debug!("Unexpected packet during connect: {text}");
                        continue;
                    }
                }
                Some(Err(e)) => {
                    return Err(RelayError::SocketIo(format!("connect ack read failed: {e}")));
                }
                None => {
                    return Err(RelayError::SocketIo("connection closed waiting for CONNECT ack".into()));
                }
                _ => continue,
            }
        }

        // Connected!
        let _ = self.event_tx.send(TransportEvent::Connected);
        self.connected.notify_waiters();

        // Set up write channel
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        *self.write_tx.lock().await = Some(write_tx);

        // Clone what we need for the read/write loops
        let event_tx = self.event_tx.clone();
        let connected = self.connected.clone();
        let rpc_manager = self.rpc_manager.clone();
        let key = self.key.clone();

        // Spawn write loop
        let ws_write = Arc::new(Mutex::new(ws_write));
        let ws_write_for_tx = ws_write.clone();

        // Write forwarding task
        tokio::spawn(async move {
            while let Some(msg) = write_rx.recv().await {
                let mut w = ws_write_for_tx.lock().await;
                if w.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
        });

        // Note: Engine.IO v4 ping/pong is handled in the read loop —
        // server sends "2" (ping), we respond with "3" (pong) via write_tx.
        // No need for a proactive ping task.

        // Spawn read loop
        let write_tx_for_read = self.write_tx.clone();
        let reconnect_tx = self.reconnect_tx.clone();
        tokio::spawn(async move {
            while let Some(msg) = ws_read.next().await {
                match msg {
                    Ok(Message::Text(text)) => {
                        Self::handle_message(
                            &text,
                            &event_tx,
                            &connected,
                            &rpc_manager,
                            &key,
                            &write_tx_for_read,
                        )
                        .await;
                    }
                    Ok(Message::Close(_)) => {
                        let _ = event_tx.send(TransportEvent::Disconnected("closed".into()));
                        let _ = reconnect_tx.send(());
                        break;
                    }
                    Err(e) => {
                        error!("WebSocket read error: {e}");
                        let _ = event_tx.send(TransportEvent::Disconnected(e.to_string()));
                        let _ = reconnect_tx.send(());
                        break;
                    }
                    _ => {}
                }
            }
            // Connection ended unexpectedly (stream ended)
            let _ = reconnect_tx.send(());
        });

        Ok(())
    }

    /// Parse an incoming Engine.IO/Socket.IO message.
    async fn handle_message(
        text: &str,
        event_tx: &mpsc::UnboundedSender<TransportEvent>,
        connected: &Arc<Notify>,
        rpc_manager: &Arc<Mutex<RpcHandlerManager>>,
        key: &Arc<Mutex<[u8; 32]>>,
        write_tx: &Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    ) {
        // Engine.IO PING from server — respond with PONG immediately
        if text == "2" {
            if let Some(tx) = write_tx.lock().await.as_ref() {
                let _ = tx.send("3".into());
            }
            return;
        }
        if text == "3" {
            return; // pong (response to our ping, ignore)
        }

        if text.starts_with("40") {
            debug!("Socket.IO connected (namespace ack)");
            let _ = event_tx.send(TransportEvent::Connected);
            connected.notify_waiters();
            return;
        }

        if text.starts_with("44") {
            let body = &text[2..];
            error!("Socket.IO error: {body}");
            let _ = event_tx.send(TransportEvent::Error(body.into()));
            return;
        }

        // Socket.IO EVENT: "42[...]" or with ack ID: "42<id>[...]"
        // Socket.IO ACK request: "43<id>[...]"
        if text.starts_with("42") || text.starts_with("43") {
            let after_prefix = &text[2..];

            // Parse optional ack ID (digits before the '[')
            let mut ack_id: Option<&str> = None;
            let json_start = after_prefix.find('[').unwrap_or(0);
            if json_start > 0 {
                let id_str = &after_prefix[..json_start];
                if id_str.chars().all(|c| c.is_ascii_digit()) {
                    ack_id = Some(id_str);
                }
            }

            let json_str = &after_prefix[json_start..];
            let arr: serde_json::Value = match serde_json::from_str(json_str) {
                Ok(v) => v,
                Err(e) => {
                    warn!("Failed to parse SIO event: {e}");
                    return;
                }
            };

            let event_name = arr.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let data = arr.get(1).cloned().unwrap_or(serde_json::Value::Null);

            match event_name {
                "update" => {
                    let _ = event_tx.send(TransportEvent::Update(data));
                }
                "ephemeral" => {
                    if data.get("type").and_then(|t| t.as_str())
                        == Some("encryption-key-changed")
                    {
                        debug!("Encryption key changed on server");
                        let _ = event_tx.send(TransportEvent::EphemeralKeyChanged);
                    }
                }
                "rpc-request" => {
                    let method = data
                        .get("method")
                        .and_then(|m| m.as_str())
                        .unwrap_or("");
                    let params = data
                        .get("params")
                        .and_then(|p| p.as_str())
                        .unwrap_or("");

                    let k = *key.lock().await;
                    let response = rpc_manager
                        .lock()
                        .await
                        .handle_request_async(method, params, &k)
                        .await;

                    debug!("RPC {method} handled, ack_id={:?}", ack_id);

                    // Send ACK back if the server expects one (emitWithAck)
                    if let Some(id) = ack_id {
                        let ack_packet = format!("43{}[{}]", id, serde_json::json!(response));
                        if let Some(tx) = write_tx.lock().await.as_ref() {
                            let _ = tx.send(ack_packet);
                        }
                    }
                }
                "rpc-registered" => {
                    let method = data.get("method").and_then(|m| m.as_str()).unwrap_or("?");
                    debug!("RPC method registered on server: {method}");
                }
                "rpc-error" => {
                    warn!("RPC error from server: {data}");
                }
                "error" => {
                    let _ = event_tx.send(TransportEvent::Error(format!("{data}")));
                }
                "close" => {
                    let _ = event_tx.send(TransportEvent::Disconnected("server closed".into()));
                }
                _ => {
                    debug!("Unknown SIO event: {event_name}");
                }
            }
            return;
        }

        debug!("Unhandled EIO message: {}", &text[..text.len().min(80)]);
    }

    /// Send a Socket.IO event: 42["eventName", data]
    async fn emit_raw(&self, event: &str, data: &serde_json::Value) -> Result<(), RelayError> {
        let packet = format!("42{}", serde_json::json!([event, data]));
        if let Some(tx) = self.write_tx.lock().await.as_ref() {
            tx.send(packet)
                .map_err(|e| RelayError::SocketIo(format!("send failed: {e}")))?;
        }
        Ok(())
    }

    pub async fn wait_for_connection(
        &self,
        timeout: std::time::Duration,
    ) -> Result<(), RelayError> {
        tokio::time::timeout(timeout, self.connected.notified())
            .await
            .map_err(|_| RelayError::ConnectionTimeout)?;
        Ok(())
    }

    pub async fn recv_event(&self) -> Option<TransportEvent> {
        self.event_rx.lock().await.recv().await
    }

    pub async fn send_message(&self, content: &serde_json::Value) -> Result<(), RelayError> {
        let key = *self.key.lock().await;
        let encrypted = chell_crypto::encrypt_to_base64(content, &key)?;
        let payload = serde_json::json!({
            "sid": self.session_id,
            "message": encrypted,
        });
        self.emit_raw("message", &payload).await
    }

    pub async fn send_keep_alive(&self, thinking: bool, mode: &str) -> Result<(), RelayError> {
        let payload = serde_json::json!({
            "sid": self.session_id,
            "time": chrono::Utc::now().timestamp_millis(),
            "thinking": thinking,
            "mode": mode,
        });
        self.emit_raw("session-alive", &payload).await
    }

    pub async fn send_session_end(&self) -> Result<(), RelayError> {
        let payload = serde_json::json!({
            "sid": self.session_id,
            "time": chrono::Utc::now().timestamp_millis(),
        });
        self.emit_raw("session-end", &payload).await
    }

    pub async fn update_metadata(
        &self,
        expected_version: i64,
        metadata: &serde_json::Value,
    ) -> Result<(i64, serde_json::Value), RelayError> {
        let key = *self.key.lock().await;
        let encrypted = chell_crypto::encrypt_to_base64(metadata, &key)?;
        let payload = serde_json::json!({
            "sid": self.session_id,
            "expectedVersion": expected_version,
            "metadata": encrypted,
        });
        self.emit_raw("update-metadata", &payload).await?;
        Ok((expected_version + 1, metadata.clone()))
    }

    /// Update agent state (encrypted, versioned).
    pub async fn update_agent_state(
        &self,
        expected_version: i64,
        state: &serde_json::Value,
    ) -> Result<i64, RelayError> {
        let key = *self.key.lock().await;
        let encrypted = chell_crypto::encrypt_to_base64(state, &key)?;
        let payload = serde_json::json!({
            "sid": self.session_id,
            "expectedVersion": expected_version,
            "agentState": encrypted,
        });
        self.emit_raw("update-state", &payload).await?;
        Ok(expected_version + 1)
    }

    pub async fn register_rpc(&self, method: &str) -> Result<(), RelayError> {
        let prefixed = format!("{}:{method}", self.session_id);
        self.emit_raw("rpc-register", &serde_json::json!({ "method": prefixed }))
            .await
    }

    /// Re-register all RPC methods that are in the handler manager.
    /// Used to recover from race conditions where initial registration was lost.
    pub async fn re_register_all_rpcs(&self) -> Result<(), RelayError> {
        let methods = self.rpc_manager.lock().await.registered_methods();
        for method in methods {
            debug!("Re-registering RPC: {method}");
            self.emit_raw("rpc-register", &serde_json::json!({ "method": method }))
                .await?;
        }
        Ok(())
    }

    pub async fn disconnect(&self) -> Result<(), RelayError> {
        // Send Socket.IO disconnect: "41"
        if let Some(tx) = self.write_tx.lock().await.as_ref() {
            let _ = tx.send("41".into());
        }
        Ok(())
    }

    /// Start the automatic reconnection loop.
    /// This spawns a background task that listens for disconnection signals
    /// and reconnects with exponential backoff.
    pub fn start_reconnect_loop(self: &Arc<Self>) {
        let client = Arc::clone(self);
        let reconnect_rx = Arc::clone(&self.reconnect_rx);

        tokio::spawn(async move {
            let mut reconnect_attempt = 0u32;
            let max_backoff_secs = 30u64;

            loop {
                // Wait for reconnection signal
                {
                    let mut rx = reconnect_rx.lock().await;
                    if rx.recv().await.is_none() {
                        // Channel closed, exit loop
                        break;
                    }
                }

                // Got disconnect signal, try to reconnect with backoff
                loop {
                    let backoff = std::cmp::min(
                        1u64 << reconnect_attempt.min(5),
                        max_backoff_secs,
                    );
                    reconnect_attempt = reconnect_attempt.saturating_add(1);

                    warn!(
                        "Connection lost, reconnecting in {}s (attempt {})",
                        backoff, reconnect_attempt
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;

                    match client.connect().await {
                        Ok(()) => {
                            debug!("Reconnected successfully");
                            reconnect_attempt = 0;
                            // Re-register RPC handlers
                            if let Err(e) = client.re_register_all_rpcs().await {
                                warn!("Failed to re-register RPCs: {e}");
                            }
                            break; // Exit reconnect loop, wait for next disconnect
                        }
                        Err(e) => {
                            warn!("Reconnect failed: {e}");
                            // Continue loop to retry
                        }
                    }
                }
            }
        });
    }
}
