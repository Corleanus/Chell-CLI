use anyhow::{Context, Result};
use chell_relay::auth0;
use chell_relay::config::RelayConfig;
use chell_relay::credentials::{
    Auth0Credentials, Credentials, CredentialsStore, RelayCredentials, RelayUserCredentials,
};
use tracing::info;

use super::config;

/// Auth0 login flow.
pub async fn login(headless: bool) -> Result<()> {
    let relay_config = RelayConfig::default();
    let store = CredentialsStore::new(&config::chell_home());

    // Check for existing credentials
    if store.read().is_some() {
        eprintln!("Already authenticated. Use `chell auth logout` to clear credentials.");
        return Ok(());
    }

    eprintln!("Authenticating with Auth0...\n");

    // Get Auth0 tokens
    let token_response = if headless {
        // Device code flow
        let device = auth0::start_device_auth(&relay_config)
            .await
            .context("failed to start device auth")?;

        eprintln!("To authenticate, visit:");
        eprintln!("  {}", device.verification_uri_complete);
        eprintln!();
        eprintln!("Or go to: {}", device.verification_uri);
        eprintln!("And enter code: {}", device.user_code);
        eprintln!();
        eprintln!("Waiting for authentication...");

        auth0::poll_for_token(
            &relay_config,
            &device.device_code,
            device.interval,
            device.expires_in,
        )
        .await
        .context("device auth failed")?
    } else {
        // Browser PKCE flow
        auth0::browser_auth(&relay_config)
            .await
            .context("browser auth failed")?
    };

    info!("Auth0 tokens obtained");
    eprintln!("Auth0 authentication successful!");

    // Exchange with relay server
    eprint!("Exchanging with relay server... ");

    // Create a temporary client for the exchange (no token yet)
    let dummy_creds = Credentials {
        secret: [0u8; 32],
        token: String::new(),
        auth0: None,
        relay: None,
    };
    let client = chell_relay::RelayClient::new(relay_config.clone(), &dummy_creds);

    let relay_resp = client
        .auth0_exchange(&token_response.id_token)
        .await
        .context("relay auth exchange failed")?;

    eprintln!("done!");

    // Parse encryption key
    let secret = if let Some(ref key_b64) = relay_resp.encryption_key {
        chell_crypto::parse_key(key_b64).context("invalid encryption key from server")?
    } else {
        // Generate a new key if server doesn't provide one (shouldn't happen with Auth0)
        let mut key = [0u8; 32];
        use rand::RngCore;
        rand::rngs::OsRng.fill_bytes(&mut key);
        key
    };

    // Build credentials
    let credentials = Credentials {
        secret,
        token: relay_resp.token.clone(),
        auth0: Some(Auth0Credentials {
            id_token: token_response.id_token,
            access_token: Some(token_response.access_token),
            refresh_token: token_response.refresh_token,
            expires_at: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    + token_response.expires_in,
            ),
        }),
        relay: Some(RelayCredentials {
            user_id: relay_resp.user_id.clone(),
            device_id: relay_resp.device.as_ref().map(|d| d.id.clone()),
            user: RelayUserCredentials::from(&relay_resp.user),
        }),
    };

    // Save to disk
    store
        .write(&credentials)
        .context("failed to save credentials")?;

    eprintln!();
    eprintln!("Authenticated as: {}", relay_resp.user.email.as_deref().unwrap_or("unknown"));
    eprintln!("Credentials saved to: {}", store.path().display());

    Ok(())
}

/// Clear stored credentials.
pub async fn logout() -> Result<()> {
    let store = CredentialsStore::new(&config::chell_home());
    store.clear().context("failed to clear credentials")?;
    eprintln!("Credentials cleared.");
    Ok(())
}
