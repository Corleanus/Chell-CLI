//! Session driver trait and terminal implementation.

use anyhow::Result;
use chell_relay::session::SessionClient;
use std::future::Future;
use std::pin::Pin;

/// Trait for session types — terminal is one, future: agentic, MCP, etc.
pub trait SessionDriver: Send {
    fn start(
        &mut self,
        session: &SessionClient,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>>;

    fn stop(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>>;

    fn rpc_methods(&self) -> Vec<String>;
}

/// Terminal session driver — spawns a PTY and streams output.
pub struct TerminalDriver {
    shell: String,
    working_dir: String,
}

impl TerminalDriver {
    pub fn new(shell: String, working_dir: String) -> Self {
        Self {
            shell,
            working_dir,
        }
    }

    pub fn shell(&self) -> &str {
        &self.shell
    }

    pub fn working_dir(&self) -> &str {
        &self.working_dir
    }
}

impl SessionDriver for TerminalDriver {
    fn start(
        &mut self,
        _session: &SessionClient,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            // PTY spawning is handled by the CLI binary since it needs to own
            // the stdin/stdout/signal handlers. This driver provides the
            // configuration and RPC method list.
            Ok(())
        })
    }

    fn stop(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move { Ok(()) })
    }

    fn rpc_methods(&self) -> Vec<String> {
        vec![
            "terminal:stdin".into(),
            "terminal:resize".into(),
            "terminal:close".into(),
        ]
    }
}
