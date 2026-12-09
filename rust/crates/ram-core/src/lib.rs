//! Core of the Roblox account manager, shared by the Windows app and tests.
//! Everything here is platform-independent except `platform` (Windows only).

pub mod bulk_edit;
pub mod code;
pub mod email;
pub mod error;
pub mod gmail;
pub mod game_access;
pub mod launch_options;
pub mod login;
pub mod models;
pub mod moderation;
pub mod roblox;
pub mod status;
pub mod target;
pub mod time;
pub mod totp;
pub mod update;
pub mod vault;

#[cfg(windows)]
pub mod platform;

pub use error::{Error, Result};

/// The built-in join-group example script (`ram` browser code).
pub const JOIN_GROUP_EXAMPLE: &str = include_str!("../assets/join-group.js");
