use crate::error::RelayError;
use crate::types::RelayUser;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// In-memory credentials, with the secret as raw bytes.
#[derive(Debug, Clone)]
pub struct Credentials {
    /// 32-byte encryption key
    pub secret: [u8; 32],
    /// Relay JWT
    pub token: String,
    /// Auth0 tokens
    pub auth0: Option<Auth0Credentials>,
    /// Relay user info
    pub relay: Option<RelayCredentials>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Auth0Credentials {
    pub id_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayCredentials {
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub user: RelayUserCredentials,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayUserCredentials {
    pub id: String,
    pub auth0_user_id: String,
    pub security_mode: String,
}

impl From<&RelayUser> for RelayUserCredentials {
    fn from(u: &RelayUser) -> Self {
        Self {
            id: u.id.clone(),
            auth0_user_id: u.auth0_user_id.clone(),
            security_mode: u.security_mode.clone(),
        }
    }
}

/// On-disk JSON format (`~/.chell/access.key`).
#[derive(Debug, Serialize, Deserialize)]
struct CredentialsFile {
    secret: String,
    token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth0: Option<Auth0Credentials>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relay: Option<RelayCredentials>,
}

/// Manages reading/writing credentials to `~/.chell/access.key`.
pub struct CredentialsStore {
    path: PathBuf,
}

impl CredentialsStore {
    pub fn new(chell_home: &Path) -> Self {
        Self {
            path: chell_home.join("access.key"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read credentials from disk. Returns None if file doesn't exist or is invalid.
    pub fn read(&self) -> Option<Credentials> {
        let content = std::fs::read_to_string(&self.path).ok()?;
        let file: CredentialsFile = serde_json::from_str(&content).ok()?;
        let secret_bytes = chell_crypto::decode_base64(&file.secret).ok()?;
        let secret: [u8; 32] = secret_bytes.try_into().ok()?;
        Some(Credentials {
            secret,
            token: file.token,
            auth0: file.auth0,
            relay: file.relay,
        })
    }

    /// Write credentials to disk.
    pub fn write(&self, creds: &Credentials) -> Result<(), RelayError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = CredentialsFile {
            secret: chell_crypto::encode_base64(&creds.secret),
            token: creds.token.clone(),
            auth0: creds.auth0.clone(),
            relay: creds.relay.clone(),
        };
        let json = serde_json::to_string_pretty(&file)?;
        std::fs::write(&self.path, json)?;
        Ok(())
    }

    /// Delete credentials file.
    pub fn clear(&self) -> Result<(), RelayError> {
        if self.path.exists() {
            std::fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}
