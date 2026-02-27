use serde::{Deserialize, Serialize};

/// Todo item for Live Activity updates.
#[derive(Debug, Clone, Serialize)]
pub struct TodoItem {
    pub content: String,
    pub status: String,
    pub id: String,
}

/// Push token from relay server.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushToken {
    pub id: String,
    pub token: String,
    pub created_at: Option<serde_json::Value>,
    pub updated_at: Option<serde_json::Value>,
}

/// Live Activity token from relay server.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveActivityToken {
    pub id: String,
    pub session_id: String,
    pub activity_push_token: String,
    pub device_token: Option<String>,
}

/// Push notification types.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationType {
    PromptComplete,
    PermissionRequired,
    SessionError,
    TodoUpdate,
    LiveActivityUpdate,
    Generic,
}

/// Push notification request to Chell-Notifications service.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushRequest {
    pub device_tokens: Vec<String>,
    pub notification: PushNotification,
    #[serde(rename = "type")]
    pub notification_type: NotificationType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_e2e: Option<bool>,
}

/// Push notification content.
#[derive(Debug, Clone, Serialize)]
pub struct PushNotification {
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// Push notification response.
#[derive(Debug, Deserialize)]
pub struct PushResponse {
    pub sent: u32,
    pub failed: u32,
}

/// Live Activity content state (must match Swift struct).
#[derive(Debug, Clone, Serialize)]
pub struct LiveActivityContentState {
    pub title: String,
    pub subtitle: String,
    pub progress: f64,
}

/// Live Activity update request.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveActivityUpdatePayload {
    pub device_token: String,
    pub activity_push_token: String,
    pub event: String,
    pub content_state: LiveActivityContentState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_e2e: Option<bool>,
}

/// Configuration for the notifications service.
#[derive(Debug, Clone)]
pub struct NotificationsConfig {
    /// Relay server URL (for fetching push tokens)
    pub server_url: String,
    /// Chell-Notifications service URL
    pub notifications_url: String,
    /// API key for the notifications service
    pub notifications_api_key: String,
}
