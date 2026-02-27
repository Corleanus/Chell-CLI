//! Push notification client for Chell-Notifications service.

use crate::error::NotificationError;
use crate::types::*;
use tracing::debug;

/// Push notification client.
#[derive(Clone)]
pub struct PushClient {
    config: NotificationsConfig,
    http: reqwest::Client,
    token: String,
    is_e2e: bool,
}

impl PushClient {
    pub fn new(config: NotificationsConfig, token: &str, security_mode: Option<&str>) -> Self {
        Self {
            config,
            http: reqwest::Client::new(),
            token: token.into(),
            is_e2e: security_mode == Some("e2e"),
        }
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// Fetch all push tokens for the authenticated user.
    pub async fn fetch_push_tokens(&self) -> Result<Vec<PushToken>, NotificationError> {
        #[derive(serde::Deserialize)]
        struct Resp {
            tokens: Vec<PushToken>,
        }

        let resp: Resp = self
            .http
            .get(format!("{}/v1/push-tokens", self.config.server_url))
            .header("Authorization", self.auth_header())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        debug!("[PUSH] fetched {} push tokens", resp.tokens.len());
        Ok(resp.tokens)
    }

    /// Fetch Live Activity token for a session.
    pub async fn fetch_live_activity_token(
        &self,
        session_id: &str,
    ) -> Result<Option<LiveActivityToken>, NotificationError> {
        #[derive(serde::Deserialize)]
        struct Resp {
            token: Option<LiveActivityToken>,
        }

        let resp = self
            .http
            .get(format!(
                "{}/v1/live-activity-tokens/{session_id}",
                self.config.server_url
            ))
            .header("Authorization", self.auth_header())
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await;

        match resp {
            Ok(r) => {
                let data: Resp = r.error_for_status()?.json().await?;
                Ok(data.token)
            }
            Err(e) => {
                debug!("[PUSH] failed to fetch live activity token: {e}");
                Ok(None)
            }
        }
    }

    /// Send a push notification via Chell-Notifications.
    pub async fn send_notification(
        &self,
        request: &PushRequest,
    ) -> Result<PushResponse, NotificationError> {
        debug!(
            "[PUSH] sending to {} devices, is_e2e: {}",
            request.device_tokens.len(),
            self.is_e2e
        );

        let mut req = serde_json::to_value(request).unwrap();
        if self.is_e2e {
            req["isE2E"] = serde_json::json!(true);
        }

        let resp: PushResponse = self
            .http
            .post(format!("{}/push/send", self.config.notifications_url))
            .header("Content-Type", "application/json")
            .header("X-API-Key", &self.config.notifications_api_key)
            .json(&req)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        debug!("[PUSH] sent: {}, failed: {}", resp.sent, resp.failed);
        Ok(resp)
    }

    /// Send to all registered devices for this user.
    pub async fn send_to_all_devices(
        &self,
        title: &str,
        body: &str,
        data: Option<serde_json::Value>,
        session_id: Option<&str>,
    ) -> Result<(), NotificationError> {
        let tokens = self.fetch_push_tokens().await?;
        if tokens.is_empty() {
            debug!("[PUSH] no push tokens found");
            return Ok(());
        }

        let device_tokens: Vec<String> = tokens.into_iter().map(|t| t.token).collect();

        let request = PushRequest {
            device_tokens,
            notification: PushNotification {
                title: title.into(),
                body: body.into(),
                sound: Some("default".into()),
                data: data.clone(),
            },
            notification_type: NotificationType::Generic,
            priority: Some("normal".into()),
            session_id: session_id.map(Into::into),
            session_name: None,
            is_e2e: if self.is_e2e { Some(true) } else { None },
        };

        self.send_notification(&request).await?;
        Ok(())
    }

    /// Update a Live Activity.
    pub async fn update_live_activity(
        &self,
        session_id: &str,
        session_name: &str,
        todos: &[TodoItem],
    ) -> Result<(), NotificationError> {
        let activity_token = match self.fetch_live_activity_token(session_id).await? {
            Some(t) => t,
            None => {
                debug!("[PUSH] no live activity token for session");
                return Ok(());
            }
        };

        let total = todos.len();
        let completed = todos.iter().filter(|t| t.status == "completed").count();
        let in_progress = todos.iter().filter(|t| t.status == "in_progress").count();

        let (title, subtitle) = if completed == total && total > 0 {
            (
                "All Tasks Complete!".into(),
                format!("Completed {total} of {total} tasks"),
            )
        } else if in_progress > 0 {
            let current = todos.iter().find(|t| t.status == "in_progress");
            (
                session_name.to_string(),
                current
                    .map(|t| t.content.clone())
                    .unwrap_or_else(|| format!("{completed} of {total} completed")),
            )
        } else {
            (
                session_name.to_string(),
                format!("{completed} of {total} completed"),
            )
        };

        let progress = if total > 0 {
            (completed + in_progress) as f64 / total as f64
        } else {
            0.0
        };
        let is_complete = completed == total && total > 0;

        let payload = LiveActivityUpdatePayload {
            device_token: activity_token.device_token.unwrap_or_default(),
            activity_push_token: activity_token.activity_push_token,
            event: if is_complete { "end" } else { "update" }.into(),
            content_state: LiveActivityContentState {
                title,
                subtitle,
                progress,
            },
            is_e2e: if self.is_e2e { Some(true) } else { None },
        };

        self.http
            .post(format!(
                "{}/live-activity/update",
                self.config.notifications_url
            ))
            .header("Content-Type", "application/json")
            .header("X-API-Key", &self.config.notifications_api_key)
            .json(&payload)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?;

        debug!("[PUSH] live activity updated");
        Ok(())
    }
}
