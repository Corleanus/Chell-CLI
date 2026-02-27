/// Relay server configuration.
#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// Base URL for the relay API (e.g., `https://auth.cerulin.com`)
    pub server_url: String,
    /// Notifications service URL
    pub notifications_url: String,
    /// Notifications API key
    pub notifications_api_key: String,
    /// Auth0 domain
    pub auth0_domain: String,
    /// Auth0 client ID
    pub auth0_client_id: String,
    /// Auth0 audience
    pub auth0_audience: String,
    /// Local callback port for PKCE flow
    pub auth0_callback_port: u16,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            server_url: std::env::var("CHELL_SERVER_URL")
                .unwrap_or_else(|_| "https://auth.cerulin.com".into()),
            notifications_url: std::env::var("CHELL_NOTIFICATIONS_URL")
                .unwrap_or_else(|_| "https://notifications.cerulin.com".into()),
            notifications_api_key: std::env::var("NOTIFICATIONS_API_KEY").unwrap_or_else(|_| {
                option_env!("NOTIFICATIONS_API_KEY").unwrap_or("").to_string()
            }),
            auth0_domain: std::env::var("AUTH0_DOMAIN")
                .unwrap_or_else(|_| "dev-0lhjzqgswazhc4pu.us.auth0.com".into()),
            auth0_client_id: std::env::var("AUTH0_CLIENT_ID")
                .unwrap_or_else(|_| "T75PF7zzjlkCtntktI8VXwlsfuLJbJqf".into()),
            auth0_audience: std::env::var("AUTH0_AUDIENCE")
                .unwrap_or_else(|_| "api.cerulin.com".into()),
            auth0_callback_port: 18089,
        }
    }
}
