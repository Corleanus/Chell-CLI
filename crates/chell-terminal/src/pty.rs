//! PTY spawning and management via portable-pty.

use anyhow::{Context, Result};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use tracing::debug;

/// Shell type flags mapping.
pub const SHELL_FLAGS: &[(&str, &str)] = &[
    ("-ps", "powershell.exe"),
    ("-psc", "pwsh"),
    ("-sh", "/bin/sh"),
    ("-zsh", "/bin/zsh"),
    ("-bash", "/bin/bash"),
    ("-fish", "/usr/bin/fish"),
    ("-cmd", "cmd.exe"),
];

/// Resolve shell path from flag or default.
pub fn resolve_shell(flag: Option<&str>) -> String {
    if let Some(flag) = flag {
        // Check if it's a known flag
        for (f, shell) in SHELL_FLAGS {
            if flag == *f {
                return (*shell).into();
            }
        }
        // If it doesn't start with '-', treat as custom path
        if !flag.starts_with('-') {
            return flag.into();
        }
    }
    // Default: SHELL env var or platform default
    std::env::var("SHELL").unwrap_or_else(|_| {
        if cfg!(windows) {
            "powershell.exe".into()
        } else {
            "/bin/bash".into()
        }
    })
}

/// Handle to a running PTY process.
pub struct PtyHandle {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    reader: Box<dyn Read + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl PtyHandle {
    /// Spawn a new PTY with the given shell/command and configuration.
    ///
    /// `args` are passed to the command (e.g., `["--print", "--output-format", "stream-json"]`).
    /// `session_type` sets the `CHELL_SESSION_TYPE` env var (e.g., "terminal", "claude").
    pub fn spawn(
        shell: &str,
        working_dir: &str,
        cols: u16,
        rows: u16,
        session_id: &str,
        session_type: &str,
        args: Vec<String>,
        extra_env: Vec<(String, String)>,
    ) -> Result<Self> {
        let pty_system = native_pty_system();

        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open PTY")?;

        let mut cmd = CommandBuilder::new(shell);
        for arg in &args {
            cmd.arg(arg);
        }
        cmd.cwd(working_dir);

        // Set environment variables
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("CHELL_SESSION_ID", session_id);
        cmd.env("CHELL_SESSION_TYPE", session_type);

        for (key, value) in extra_env {
            cmd.env(key, value);
        }

        let child = pair.slave.spawn_command(cmd).context("failed to spawn shell")?;

        // Drop the slave — the child now owns it
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().context("failed to clone PTY reader")?;
        let writer = pair.master.take_writer().context("failed to take PTY writer")?;

        debug!("[PTY] spawned shell: {shell}, cwd: {working_dir}");

        Ok(Self {
            master: pair.master,
            writer,
            reader,
            child,
        })
    }

    /// Write data to the PTY (stdin).
    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        self.writer.write_all(data)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Read data from the PTY (stdout). Blocks until data is available.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.reader.read(buf)?;
        Ok(n)
    }

    /// Get a cloned reader for spawning a read thread.
    pub fn clone_reader(&self) -> Result<Box<dyn Read + Send>> {
        self.master.try_clone_reader().context("failed to clone reader")
    }

    /// Resize the PTY.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to resize PTY")?;
        debug!("[PTY] resized to {cols}x{rows}");
        Ok(())
    }

    /// Kill the PTY child process.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    /// Wait for the child process to exit. Returns (exit_code, signal).
    pub fn wait(&mut self) -> Result<(Option<u32>, Option<u32>)> {
        let status = self.child.wait()?;
        let code = status.exit_code();
        // portable-pty doesn't expose signal directly, so we return None
        Ok((Some(code), None))
    }
}
