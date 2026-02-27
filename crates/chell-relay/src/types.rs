use serde::{Deserialize, Serialize};

/// Session as returned by the relay API (with decrypted fields).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub seq: i64,
    /// Decrypted metadata
    pub metadata: Option<serde_json::Value>,
    pub metadata_version: i64,
    /// Decrypted agent state
    pub agent_state: Option<serde_json::Value>,
    pub agent_state_version: i64,
}

/// Raw session from server (encrypted fields are base64 strings, timestamps are epoch millis).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawSession {
    pub id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub seq: i64,
    pub metadata: Option<String>,
    pub metadata_version: i64,
    pub agent_state: Option<String>,
    pub agent_state_version: i64,
}

/// Response from POST /v1/sessions
#[derive(Debug, Deserialize)]
pub struct CreateSessionResponse {
    pub session: RawSession,
}

/// Response from GET /v1/sessions/{id}
#[derive(Debug, Deserialize)]
pub struct GetSessionResponse {
    pub session: Option<RawSession>,
}

/// Auth0 relay exchange response from POST /v1/auth/auth0
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayAuthResponse {
    pub success: bool,
    pub token: String,
    pub user_id: String,
    pub user: RelayUser,
    pub encryption_key: Option<String>,
    pub device: Option<RelayDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayUser {
    pub id: String,
    pub auth0_user_id: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub security_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayDevice {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub device_type: String,
}

/// Auth0 token response
#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub id_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub expires_in: u64,
}

/// Auth0 device code response
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// Encryption key response from GET /v1/auth/auth0/key
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptionKeyResponse {
    pub encryption_key: Option<String>,
}

/// Server capabilities response from GET /v1/capabilities
#[derive(Debug, Clone, Deserialize)]
pub struct ServerCapabilities {
    #[serde(default)]
    pub terminal: bool,
    #[serde(default)]
    pub ssh_terminal: bool,
}

/// Session metadata sent to the relay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    pub path: String,
    pub host: String,
    pub version: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    pub lifecycle_state: String,
    pub lifecycle_state_since: u64,
    pub session_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    /// Summary generated during the session
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<MetadataSummary>,
    /// Flatten any extra fields
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataSummary {
    pub text: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
}

/// Message content sent over Socket.IO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageContent {
    pub role: String,
    pub content: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}

/// Socket.IO update event body
#[derive(Debug, Clone, Deserialize)]
pub struct Update {
    pub body: Option<UpdateBody>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t")]
pub enum UpdateBody {
    #[serde(rename = "new-message")]
    NewMessage { message: UpdateMessage },
    #[serde(rename = "update-session")]
    UpdateSession {
        metadata: Option<VersionedField>,
        #[serde(rename = "agentState")]
        agent_state: Option<VersionedField>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateMessage {
    pub content: UpdateMessageContent,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t")]
pub enum UpdateMessageContent {
    #[serde(rename = "encrypted")]
    Encrypted { c: String },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VersionedField {
    pub version: i64,
    pub value: Option<String>,
}

