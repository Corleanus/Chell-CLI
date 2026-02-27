//! Auth0 PKCE and Device Code flows.

use crate::config::RelayConfig;
use crate::error::RelayError;
use crate::types::{DeviceCodeResponse, TokenResponse};
use rand::RngCore;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info};

/// Start the browser-based PKCE authentication flow.
///
/// Opens the user's browser, listens on localhost:18089/callback,
/// exchanges the authorization code for tokens.
pub async fn browser_auth(config: &RelayConfig) -> Result<TokenResponse, RelayError> {
    let (verifier, challenge) = generate_pkce();
    let mut state_bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut state_bytes);
    let state = hex::encode(state_bytes);

    let port = config.auth0_callback_port;
    let redirect_uri = format!("http://localhost:{port}/callback");

    // Build authorization URL
    let params = [
        ("response_type", "code"),
        ("client_id", &config.auth0_client_id),
        ("redirect_uri", &redirect_uri),
        ("scope", "openid profile email offline_access"),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("audience", &config.auth0_audience),
    ];
    let query = serde_urlencoded::to_string(&params).unwrap();
    let auth_url = format!("https://{}/authorize?{}", config.auth0_domain, query);

    // Start local HTTP server
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await
        .map_err(|e| RelayError::Other(format!("failed to bind callback port {port}: {e}")))?;

    info!("Opening browser for authentication...");
    eprintln!("Opening browser for authentication...");
    eprintln!("If browser doesn't open, visit:\n{auth_url}\n");

    let _ = open::that(&auth_url);

    // Wait for callback (with 5-minute timeout)
    let token = tokio::time::timeout(
        std::time::Duration::from_secs(300),
        wait_for_callback(listener, &state, &verifier, config),
    )
    .await
    .map_err(|_| RelayError::Other("authentication timed out".into()))??;

    Ok(token)
}

/// Wait for the OAuth callback on the local server.
async fn wait_for_callback(
    listener: tokio::net::TcpListener,
    expected_state: &str,
    verifier: &str,
    config: &RelayConfig,
) -> Result<TokenResponse, RelayError> {
    loop {
        let (mut stream, _) = listener.accept().await
            .map_err(|e| RelayError::Other(format!("accept failed: {e}")))?;

        // Read the HTTP request
        let mut buf = vec![0u8; 4096];
        let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await
            .map_err(|e| RelayError::Other(format!("read failed: {e}")))?;
        let request = String::from_utf8_lossy(&buf[..n]);

        // Parse the first line to get the path
        let first_line = request.lines().next().unwrap_or("");
        let path = first_line.split_whitespace().nth(1).unwrap_or("");

        if !path.starts_with("/callback") {
            let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nNot found";
            let _ = stream.write_all(response.as_bytes()).await;
            continue;
        }

        // Parse query parameters from the callback URL
        let query_str = path.split('?').nth(1).unwrap_or("");
        let params: std::collections::HashMap<String, String> =
            serde_urlencoded::from_str(query_str).unwrap_or_default();

        // Check for errors
        if let Some(error) = params.get("error") {
            let desc = params.get("error_description").cloned().unwrap_or_default();
            send_html_response(&mut stream, false, &format!("{error}: {desc}")).await;
            return Err(RelayError::AuthFailed(desc));
        }

        // Validate state
        let returned_state = params.get("state").map(|s| s.as_str()).unwrap_or("");
        if returned_state != expected_state {
            send_html_response(&mut stream, false, "Invalid state parameter").await;
            return Err(RelayError::AuthFailed("invalid state parameter".into()));
        }

        let code = params.get("code").cloned().unwrap_or_default();
        if code.is_empty() {
            send_html_response(&mut stream, false, "No authorization code received").await;
            return Err(RelayError::AuthFailed("no authorization code".into()));
        }

        // Exchange code for tokens
        let port = config.auth0_callback_port;
        let redirect_uri = format!("http://localhost:{port}/callback");
        match exchange_code(&code, verifier, &redirect_uri, config).await {
            Ok(token) => {
                send_html_response(&mut stream, true, "Authentication Successful").await;
                return Ok(token);
            }
            Err(e) => {
                send_html_response(&mut stream, false, &e.to_string()).await;
                return Err(e);
            }
        }
    }
}

/// Exchange authorization code for tokens.
async fn exchange_code(
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    config: &RelayConfig,
) -> Result<TokenResponse, RelayError> {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("https://{}/oauth/token", config.auth0_domain))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", &config.auth0_client_id),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<TokenResponse>()
        .await?;
    Ok(resp)
}

/// Send an HTML response back to the browser.
async fn send_html_response(stream: &mut tokio::net::TcpStream, success: bool, message: &str) {
    let (color, icon) = if success {
        ("#27ae60", "&#10003;")
    } else {
        ("#e74c3c", "&#10007;")
    };
    let body = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"></head>
<body style="font-family: system-ui; padding: 40px; text-align: center;">
<h1 style="color: {color};">{icon} {message}</h1>
<p>You can close this window and return to the terminal.</p>
</body></html>"#
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = tokio::io::AsyncWriteExt::write_all(stream, response.as_bytes()).await;
}

/// Start the device authorization flow (for headless/SSH environments).
pub async fn start_device_auth(config: &RelayConfig) -> Result<DeviceCodeResponse, RelayError> {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("https://{}/oauth/device/code", config.auth0_domain))
        .form(&[
            ("client_id", config.auth0_client_id.as_str()),
            ("scope", "openid profile email offline_access"),
            ("audience", config.auth0_audience.as_str()),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<DeviceCodeResponse>()
        .await?;
    Ok(resp)
}

/// Poll for device token after user authorizes.
pub async fn poll_for_token(
    config: &RelayConfig,
    device_code: &str,
    mut interval: u64,
    expires_in: u64,
) -> Result<TokenResponse, RelayError> {
    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(expires_in);
    let client = reqwest::Client::new();

    loop {
        if start.elapsed() > timeout {
            return Err(RelayError::Other("device authorization expired".into()));
        }

        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;

        let resp = client
            .post(format!("https://{}/oauth/token", config.auth0_domain))
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", &config.auth0_client_id),
                ("device_code", device_code),
            ])
            .send()
            .await?;

        if resp.status().is_success() {
            return Ok(resp.json::<TokenResponse>().await?);
        }

        // Parse error response
        let error_body: serde_json::Value = resp.json().await.unwrap_or_default();
        let error = error_body["error"].as_str().unwrap_or("unknown");

        match error {
            "authorization_pending" => {
                debug!("authorization pending, polling again...");
                continue;
            }
            "slow_down" => {
                interval += 5;
                continue;
            }
            "expired_token" => {
                return Err(RelayError::Other("authorization request expired".into()));
            }
            "access_denied" => {
                return Err(RelayError::AuthFailed("authorization was denied".into()));
            }
            _ => {
                let desc = error_body["error_description"]
                    .as_str()
                    .unwrap_or("unknown error");
                return Err(RelayError::AuthFailed(desc.into()));
            }
        }
    }
}

/// Generate PKCE code verifier and S256 challenge.
fn generate_pkce() -> (String, String) {
    let mut verifier_bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut verifier_bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(verifier_bytes);

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let hash = hasher.finalize();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash);

    (verifier, challenge)
}

use base64::Engine;
