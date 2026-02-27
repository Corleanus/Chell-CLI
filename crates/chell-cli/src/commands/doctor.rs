use anyhow::Result;
use chell_relay::config::RelayConfig;
use chell_relay::credentials::CredentialsStore;

use super::config;

pub async fn run() -> Result<()> {
    let relay_config = RelayConfig::default();
    let store = CredentialsStore::new(&config::chell_home());

    eprintln!("Chell Doctor");
    eprintln!("============");
    eprintln!();

    // Check chell home directory
    let home = config::chell_home();
    eprintln!("Chell home: {}", home.display());
    eprintln!("  exists: {}", home.exists());
    eprintln!();

    // Check credentials
    eprintln!("Credentials: {}", store.path().display());
    match store.read() {
        Some(creds) => {
            eprintln!("  status: authenticated");
            if let Some(ref relay) = creds.relay {
                eprintln!("  user: {}", relay.user.id);
                eprintln!("  security mode: {}", relay.user.security_mode);
            }
            if let Some(ref auth0) = creds.auth0 {
                let expired = auth0
                    .expires_at
                    .map(|exp| {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_secs();
                        exp < now
                    })
                    .unwrap_or(false);
                eprintln!("  auth0 token: {}", if expired { "expired" } else { "valid" });
            }
        }
        None => {
            eprintln!("  status: not authenticated");
        }
    }
    eprintln!();

    // Check server connectivity
    eprintln!("Server: {}", relay_config.server_url);
    match reqwest::get(&relay_config.server_url).await {
        Ok(resp) => eprintln!("  status: reachable (HTTP {})", resp.status()),
        Err(e) => eprintln!("  status: unreachable ({e})"),
    }
    eprintln!();

    // Check default shell
    let shell = chell_terminal::pty::resolve_shell(None);
    eprintln!("Default shell: {shell}");
    eprintln!(
        "  exists: {}",
        std::path::Path::new(&shell).exists() || which::which(&shell).is_ok()
    );
    eprintln!();

    // System info
    eprintln!("System:");
    eprintln!("  os: {}", std::env::consts::OS);
    eprintln!("  arch: {}", std::env::consts::ARCH);
    eprintln!(
        "  hostname: {}",
        gethostname::gethostname().to_string_lossy()
    );
    eprintln!("  chell version: {}", env!("CARGO_PKG_VERSION"));
    eprintln!();

    Ok(())
}
