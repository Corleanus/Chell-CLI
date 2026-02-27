//! Chell Relay - REST API client + Socket.IO transport
//!
//! Connects to the Chell Relay server for authentication, session management,
//! real-time messaging, RPC, and push notifications.

pub mod auth0;
pub mod client;
pub mod config;
pub mod credentials;
pub mod error;
pub mod rpc;
pub mod session;
pub mod ssh_server;
pub mod transport;
pub mod types;
pub mod ws_stream;

pub use client::RelayClient;
pub use config::RelayConfig;
pub use credentials::{Credentials, CredentialsStore};
pub use error::RelayError;
pub use session::SessionClient;
pub use transport::TransportClient;
