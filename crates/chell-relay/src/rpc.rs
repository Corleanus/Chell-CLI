//! RPC handler manager — dispatches encrypted RPC requests to registered handlers.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// An async RPC handler function.
pub type RpcHandlerFn = Arc<
    dyn Fn(serde_json::Value) -> Pin<Box<dyn Future<Output = serde_json::Value> + Send>>
        + Send
        + Sync,
>;

/// Manages RPC method registration, encryption/decryption, and handler dispatch.
pub struct RpcHandlerManager {
    handlers: HashMap<String, RpcHandlerFn>,
    scope_prefix: String,
    key: [u8; 32],
    /// Optional channel to signal decryption failures (key may be stale).
    decrypt_fail_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl RpcHandlerManager {
    pub fn new(scope_prefix: String, key: [u8; 32]) -> Self {
        Self {
            handlers: HashMap::new(),
            scope_prefix,
            key,
            decrypt_fail_tx: None,
        }
    }

    /// Set a channel to signal decryption failures.
    pub fn set_decrypt_fail_tx(&mut self, tx: tokio::sync::mpsc::UnboundedSender<()>) {
        self.decrypt_fail_tx = Some(tx);
    }

    pub fn set_key(&mut self, key: [u8; 32]) {
        self.key = key;
    }

    /// Get the prefixed method name: `{sessionId}:{method}`.
    fn prefixed(&self, method: &str) -> String {
        format!("{}:{method}", self.scope_prefix)
    }

    /// Register an RPC handler. The method will be prefixed with the session ID.
    pub fn register<F, Fut>(&mut self, method: &str, handler: F) -> String
    where
        F: Fn(serde_json::Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = serde_json::Value> + Send + 'static,
    {
        let prefixed = self.prefixed(method);
        self.handlers
            .insert(prefixed.clone(), Arc::new(move |v| Box::pin(handler(v))));
        prefixed
    }

    /// Handle an incoming RPC request.
    ///
    /// Handle an incoming RPC request (async).
    ///
    /// `method` is the fully-prefixed method name from the server.
    /// `params` is the base64-encoded encrypted parameters.
    /// Returns base64-encoded encrypted response.
    pub async fn handle_request_async(
        &self,
        method: &str,
        params: &str,
        key: &[u8; 32],
    ) -> String {
        let handler = match self.handlers.get(method) {
            Some(h) => h.clone(),
            None => {
                let error = serde_json::json!({"error": "Method not found"});
                return chell_crypto::encrypt_to_base64(&error, key).unwrap_or_default();
            }
        };

        let decrypted = match chell_crypto::decrypt_from_base64(params, key) {
            Ok(v) => v,
            Err(e) => {
                // Signal that decryption failed — key may be stale
                if let Some(tx) = &self.decrypt_fail_tx {
                    let _ = tx.send(());
                }
                let error = serde_json::json!({"error": format!("decrypt failed: {e}")});
                return chell_crypto::encrypt_to_base64(&error, key).unwrap_or_default();
            }
        };

        let result = (handler)(decrypted).await;
        chell_crypto::encrypt_to_base64(&result, key).unwrap_or_default()
    }

    /// Get all registered prefixed method names (for rpc-register on connect).
    pub fn registered_methods(&self) -> Vec<String> {
        self.handlers.keys().cloned().collect()
    }
}
