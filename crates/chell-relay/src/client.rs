//! REST API client for the Chell Relay server.

use crate::config::RelayConfig;
use crate::credentials::Credentials;
use crate::error::RelayError;
use crate::types::*;

/// HTTP client for relay REST endpoints.
pub struct RelayClient {
    config: RelayConfig,
    http: reqwest::Client,
    key: [u8; 32],
    token: String,
}

impl RelayClient {
    pub fn new(config: RelayConfig, credentials: &Credentials) -> Self {
        Self {
            config,
            http: reqwest::Client::new(),
            key: credentials.secret,
            token: credentials.token.clone(),
        }
    }

    pub fn config(&self) -> &RelayConfig {
        &self.config
    }

    pub fn key(&self) -> &[u8; 32] {
        &self.key
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Update the encryption key (e.g., after server-side key change).
    pub fn set_key(&mut self, key: [u8; 32]) {
        self.key = key;
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// POST /v1/auth/auth0 — exchange Auth0 ID token for relay JWT + encryption key.
    pub async fn auth0_exchange(&self, id_token: &str) -> Result<RelayAuthResponse, RelayError> {
        let hostname = gethostname::gethostname()
            .to_string_lossy()
            .to_string();
        let device_name = format!("{hostname} (CLI)");

        let resp: RelayAuthResponse = self
            .http
            .post(format!("{}/v1/auth/auth0", self.config.server_url))
            .json(&serde_json::json!({
                "idToken": id_token,
                "device": {
                    "name": device_name,
                    "type": "cli",
                    "platform": std::env::consts::OS,
                },
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        if !resp.success {
            return Err(RelayError::AuthFailed("relay auth0 exchange failed".into()));
        }
        Ok(resp)
    }

    /// GET /v1/auth/auth0/key — fetch current encryption key from server.
    pub async fn fetch_encryption_key(&self) -> Result<Option<String>, RelayError> {
        let resp: EncryptionKeyResponse = self
            .http
            .get(format!("{}/v1/auth/auth0/key", self.config.server_url))
            .header("Authorization", self.auth_header())
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp.encryption_key)
    }

    /// POST /v1/sessions — create or load session by tag.
    pub async fn create_session(
        &self,
        tag: &str,
        metadata: &serde_json::Value,
        state: Option<&serde_json::Value>,
    ) -> Result<Session, RelayError> {
        let encrypted_metadata = chell_crypto::encrypt_to_base64(metadata, &self.key)?;
        let encrypted_state = state
            .map(|s| chell_crypto::encrypt_to_base64(s, &self.key))
            .transpose()?;

        let resp: CreateSessionResponse = self
            .http
            .post(format!("{}/v1/sessions", self.config.server_url))
            .header("Authorization", self.auth_header())
            .timeout(std::time::Duration::from_secs(5))
            .json(&serde_json::json!({
                "tag": tag,
                "metadata": encrypted_metadata,
                "agentState": encrypted_state,
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        self.decrypt_raw_session(resp.session)
    }

    /// GET /v1/sessions/{id} — get an existing session.
    pub async fn get_session(&self, session_id: &str) -> Result<Option<Session>, RelayError> {
        let result = self
            .http
            .get(format!("{}/v1/sessions/{session_id}", self.config.server_url))
            .header("Authorization", self.auth_header())
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await?;

        if result.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let resp: GetSessionResponse = result.error_for_status()?.json().await?;
        match resp.session {
            Some(raw) => Ok(Some(self.decrypt_raw_session(raw)?)),
            None => Ok(None),
        }
    }

    /// GET /v1/capabilities — check server capabilities.
    pub async fn fetch_capabilities(&self) -> Result<ServerCapabilities, RelayError> {
        let resp = self
            .http
            .get(format!("{}/v1/capabilities", self.config.server_url))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json::<ServerCapabilities>()
            .await?;
        Ok(resp)
    }

    /// Decrypt a raw session's encrypted fields.
    fn decrypt_raw_session(&self, raw: RawSession) -> Result<Session, RelayError> {
        let metadata = raw
            .metadata
            .as_deref()
            .map(|b64| chell_crypto::decrypt_from_base64(b64, &self.key))
            .transpose()?;

        let agent_state = raw
            .agent_state
            .as_deref()
            .map(|b64| chell_crypto::decrypt_from_base64(b64, &self.key))
            .transpose()?;

        Ok(Session {
            id: raw.id,
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            seq: raw.seq,
            metadata,
            metadata_version: raw.metadata_version,
            agent_state,
            agent_state_version: raw.agent_state_version,
        })
    }
}
