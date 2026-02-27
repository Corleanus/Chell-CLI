//! Chell Notifications — Push notification and Live Activity client.
//!
//! Communicates with the Chell-Notifications service to send push
//! notifications to mobile devices and update iOS Live Activities.

mod client;
mod error;
mod types;

pub use client::PushClient;
pub use error::NotificationError;
pub use types::*;
