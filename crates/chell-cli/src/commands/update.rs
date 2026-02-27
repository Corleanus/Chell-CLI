use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::ffi::OsString;
use tokio::process::Command;
use tokio::time::{timeout, Duration};

const GITHUB_RELEASES_REPO: &str = "Cerulin/Chell-CLI-Releases";
const SKIP_AUTO_UPDATE_ENV: &str = "CHELL_SKIP_AUTO_UPDATE";

#[derive(Debug, Deserialize)]
struct LatestRelease {
    tag_name: String,
}

fn normalize_version(v: &str) -> String {
    v.trim().trim_start_matches('v').to_string()
}

fn parse_semver_like(v: &str) -> Option<(u64, u64, u64)> {
    let normalized = normalize_version(v);
    let parts: Vec<_> = normalized.split('.').collect();
    if parts.is_empty() {
        return None;
    }
    let major = parts.first()?.parse::<u64>().ok()?;
    let minor = parts.get(1).unwrap_or(&"0").parse::<u64>().ok()?;
    let patch = parts.get(2).unwrap_or(&"0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn is_older(current: &str, latest: &str) -> bool {
    match (parse_semver_like(current), parse_semver_like(latest)) {
        (Some(a), Some(b)) => a < b,
        _ => normalize_version(current) != normalize_version(latest),
    }
}

async fn fetch_latest_version() -> Result<String> {
    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        GITHUB_RELEASES_REPO
    );
    let release = reqwest::Client::new()
        .get(url)
        .header("User-Agent", "chell-cli")
        .send()
        .await
        .context("failed to call GitHub releases API")?
        .error_for_status()
        .context("GitHub releases API returned an error status")?
        .json::<LatestRelease>()
        .await
        .context("failed to parse GitHub releases response")?;
    Ok(normalize_version(&release.tag_name))
}

async fn fetch_latest_version_with_timeout(dur: Duration) -> Result<String> {
    timeout(dur, fetch_latest_version())
        .await
        .map_err(|_| anyhow!("timed out checking for updates"))?
}

async fn run_installer() -> Result<()> {
    #[cfg(windows)]
    let status = Command::new("powershell")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-Command")
        .arg(format!(
            "& {{ $ProgressPreference='SilentlyContinue'; irm https://raw.githubusercontent.com/{}/main/install/install.ps1 | iex }}",
            GITHUB_RELEASES_REPO
        ))
        .status()
        .await
        .context("failed to launch PowerShell installer")?;

    #[cfg(not(windows))]
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "curl -fsSL https://raw.githubusercontent.com/{}/main/install/install.sh | bash",
            GITHUB_RELEASES_REPO
        ))
        .status()
        .await
        .context("failed to launch install script")?;

    if !status.success() {
        return Err(anyhow!("installer exited with status {}", status));
    }

    Ok(())
}

pub async fn run(check_only: bool, yes: bool) -> Result<()> {
    let current = normalize_version(env!("CARGO_PKG_VERSION"));
    let latest = fetch_latest_version().await?;

    eprintln!("Current version: {}", current);
    eprintln!("Latest version:  {}", latest);

    if !is_older(&current, &latest) {
        eprintln!("Chell CLI is up to date.");
        return Ok(());
    }

    if check_only {
        eprintln!("Update available.");
        return Ok(());
    }

    if !yes {
        eprint!("Install update now? [y/N]: ");
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).ok();
        let accepted = matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes");
        if !accepted {
            eprintln!("Update cancelled.");
            return Ok(());
        }
    }

    eprintln!("Installing update...");
    run_installer().await?;
    eprintln!("Update finished.");
    Ok(())
}

pub async fn maybe_auto_update_and_reexec() -> Result<()> {
    if std::env::var(SKIP_AUTO_UPDATE_ENV).ok().as_deref() == Some("1") {
        return Ok(());
    }

    let current = normalize_version(env!("CARGO_PKG_VERSION"));
    let latest = match fetch_latest_version_with_timeout(Duration::from_secs(3)).await {
        Ok(v) => v,
        Err(_) => return Ok(()), // Never block session startup on update checks
    };

    if !is_older(&current, &latest) {
        return Ok(());
    }

    eprintln!("Update available: {} -> {}", current, latest);
    eprintln!("Installing update before starting session...");
    run_installer().await?;

    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let status = Command::new(exe)
        .args(args)
        .env(SKIP_AUTO_UPDATE_ENV, "1")
        .status()
        .await
        .context("failed to relaunch chell after update")?;

    let code = status.code().unwrap_or(1);
    std::process::exit(code);
}
