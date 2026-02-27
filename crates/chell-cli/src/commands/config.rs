use std::path::PathBuf;

/// Get the chell home directory (`~/.chell/`).
pub fn chell_home() -> PathBuf {
    if let Ok(dir) = std::env::var("CHELL_HOME_DIR") {
        let expanded = if dir.starts_with('~') {
            dirs_home().join(dir.strip_prefix("~/").unwrap_or(&dir))
        } else {
            PathBuf::from(dir)
        };
        return expanded;
    }
    dirs_home().join(".chell")
}

/// Get the server URL.
#[allow(dead_code)]
pub fn server_url() -> String {
    std::env::var("CHELL_SERVER_URL").unwrap_or_else(|_| "https://auth.cerulin.com".into())
}

fn dirs_home() -> PathBuf {
    directories::BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .expect("failed to determine home directory — set CHELL_HOME_DIR to override")
}
