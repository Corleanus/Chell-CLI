//! Chell Terminal - PTY spawning, streaming, and RPC handlers.
//!
//! Spawns an interactive terminal shell (bash/zsh/fish) and streams output
//! to the Chell mobile app via the relay's Socket.IO transport.

pub mod driver;
pub mod pty;

pub use driver::{SessionDriver, TerminalDriver};
