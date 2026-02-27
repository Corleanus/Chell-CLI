//! High-level session client that combines REST + Socket.IO.

use crate::client::RelayClient;
use crate::config::RelayConfig;
use crate::credentials::Credentials;
use crate::error::RelayError;
use crate::transport::{TransportClient, TransportEvent};
use crate::types::*;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Combined session client: owns the REST client and Socket.IO transport.
pub struct SessionClient {
    pub rest: Arc<Mutex<RelayClient>>,
    pub transport: Arc<TransportClient>,
    pub session: Session,
    metadata_version: Arc<Mutex<i64>>,
    agent_state_version: Arc<Mutex<i64>>,
}

impl SessionClient {
    /// Create a new session client from credentials and an existing session.
    pub fn new(config: RelayConfig, credentials: &Credentials, session: Session) -> Self {
        let transport = Arc::new(TransportClient::new(
            config.clone(),
            &credentials.token,
            &session.id,
            credentials.secret,
        ));
        let metadata_version = Arc::new(Mutex::new(session.metadata_version));
        let agent_state_version = Arc::new(Mutex::new(session.agent_state_version));
        Self {
            rest: Arc::new(Mutex::new(RelayClient::new(config, credentials))),
            transport,
            session,
            metadata_version,
            agent_state_version,
        }
    }

    /// Start the automatic reconnection loop for the transport.
    pub fn start_reconnect_loop(&self) {
        self.transport.start_reconnect_loop();
    }

    /// Update the encryption key everywhere: transport, RPC manager, and REST client.
    pub async fn set_key(&self, key: [u8; 32]) {
        self.transport.set_key(key).await;
        self.rest.lock().await.set_key(key);
    }

    /// Connect the Socket.IO transport.
    pub async fn connect(&self) -> Result<(), RelayError> {
        self.transport.connect().await
    }

    /// Wait for the transport to connect.
    pub async fn wait_for_connection(&self) -> Result<(), RelayError> {
        self.transport
            .wait_for_connection(std::time::Duration::from_secs(10))
            .await
    }

    /// Send a terminal output message (base64-encoded data).
    pub async fn send_terminal_output(
        &self,
        data_base64: &str,
        seq: Option<u64>,
    ) -> Result<(), RelayError> {
        let mut content = serde_json::json!({
            "role": "agent",
            "content": {
                "type": "terminal-output",
                "dataBase64": data_base64,
            },
            "meta": {
                "sentFrom": "cli",
            },
        });
        if let Some(seq) = seq {
            content["content"]["seq"] = serde_json::json!(seq);
        }
        self.transport.send_message(&content).await
    }

    /// Send a terminal exit notification.
    pub async fn send_terminal_exit(
        &self,
        exit_code: Option<i32>,
        signal: Option<i32>,
    ) -> Result<(), RelayError> {
        let content = serde_json::json!({
            "role": "agent",
            "content": {
                "type": "terminal-exit",
                "exitCode": exit_code,
                "signal": signal,
            },
            "meta": {
                "sentFrom": "cli",
            },
        });
        self.transport.send_message(&content).await
    }

    /// Notify connected clients that the PTY was resized (e.g., by the desktop).
    pub async fn send_terminal_resized(
        &self,
        cols: u16,
        rows: u16,
    ) -> Result<(), RelayError> {
        let content = serde_json::json!({
            "role": "agent",
            "content": {
                "type": "terminal-resized",
                "cols": cols,
                "rows": rows,
            },
            "meta": {
                "sentFrom": "cli",
            },
        });
        self.transport.send_message(&content).await
    }

    /// Send an arbitrary structured message (encrypted, via Socket.IO).
    ///
    /// Used to send synthesized messages (e.g., TodoWrite) to connected clients
    /// like the mobile app.
    pub async fn send_message(&self, content: &serde_json::Value) -> Result<(), RelayError> {
        self.transport.send_message(content).await
    }

    /// Send a keep-alive heartbeat.
    pub async fn keep_alive(&self, thinking: bool) -> Result<(), RelayError> {
        self.transport.send_keep_alive(thinking, "local").await
    }

    /// Update session metadata.
    pub async fn update_metadata(&self, metadata: &serde_json::Value) -> Result<(), RelayError> {
        let version = *self.metadata_version.lock().await;
        let (new_version, _) = self.transport.update_metadata(version, metadata).await?;
        *self.metadata_version.lock().await = new_version;
        Ok(())
    }

    /// Update agent state (thinking, permissions, etc.).
    pub async fn update_agent_state(
        &self,
        state: &serde_json::Value,
    ) -> Result<(), RelayError> {
        let version = *self.agent_state_version.lock().await;
        let new_version = self.transport.update_agent_state(version, state).await?;
        *self.agent_state_version.lock().await = new_version;
        Ok(())
    }

    /// Send session-end event.
    pub async fn send_session_end(&self) -> Result<(), RelayError> {
        self.transport.send_session_end().await
    }

    /// Register an RPC handler locally and with the server.
    pub async fn register_rpc_handler<F, Fut>(
        &self,
        method: &str,
        handler: F,
    ) -> Result<(), RelayError>
    where
        F: Fn(serde_json::Value) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = serde_json::Value> + Send + 'static,
    {
        // Register handler locally on the RPC manager
        self.transport.rpc_manager().lock().await.register(method, handler);
        // Tell the server we handle this method
        self.transport.register_rpc(method).await
    }

    /// Re-register all RPC methods with the server.
    pub async fn re_register_all_rpcs(&self) -> Result<(), RelayError> {
        self.transport.re_register_all_rpcs().await
    }

    /// Get the relay server URL (for building WebSocket URLs).
    pub fn server_url(&self) -> &str {
        &self.transport.config().server_url
    }

    /// Get the auth token (for WebSocket query parameters).
    pub fn token(&self) -> &str {
        self.transport.token()
    }

    /// Disconnect the transport.
    pub async fn disconnect(&self) -> Result<(), RelayError> {
        self.transport.disconnect().await
    }

    /// Receive the next transport event.
    pub async fn recv_event(&self) -> Option<TransportEvent> {
        self.transport.recv_event().await
    }
}
