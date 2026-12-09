//! Error types. `User` messages are safe to show in the UI; they never contain secrets.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    User(String),
    #[error("{message}")]
    Api { status: u16, message: String },
    #[error("Enter your authenticator code or an unused recovery code.")]
    SecondFactorRequired,
    #[error("No saved session was found. Click Sign in to reconnect this account.")]
    MissingSession,
    #[error("The password is incorrect or the encrypted file is damaged. The original file has been preserved.")]
    Crypto,
    #[error("Could not read or save the local data. Check folder permissions and available disk space.")]
    Io(#[from] std::io::Error),
    #[error("Could not reach Roblox. Check your connection and try again.")]
    Http(#[from] reqwest::Error),
    #[error("The operation was canceled.")]
    Canceled,
}

impl Error {
    pub fn user(message: impl Into<String>) -> Self {
        Error::User(message.into())
    }
    pub fn api(status: u16, message: impl Into<String>) -> Self {
        Error::Api { status, message: message.into() }
    }
    /// The HTTP status of a Roblox API failure, if this is one.
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
    /// A message suitable for the status bar (mirrors `Security.Friendly`).
    pub fn friendly(&self) -> String {
        match self {
            Error::Http(e) if e.is_timeout() => "Roblox took too long to respond. Try again.".into(),
            other => other.to_string(),
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
