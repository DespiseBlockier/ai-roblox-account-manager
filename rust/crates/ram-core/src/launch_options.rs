//! Command-line options. Ported from LaunchOptions.cs.

use std::path::PathBuf;
use zeroize::Zeroize;

use crate::error::{Error, Result};

pub const USAGE: &str = r#"RobloxAccountManager.exe ["master password"]
RobloxAccountManager.exe --password "master password"
RobloxAccountManager.exe --data-dir "D:\Manager\Data" ["master password"]

Quote passwords and paths containing spaces.
The password unlocks an existing master-password vault.
Authenticator-enabled vaults still ask for an authenticator or recovery code.
Incorrect passwords return to the normal unlock screen.
First-run setup and legacy conversion still use the setup screen.

Command-line passwords can appear in process listings and shell history.
Update restarts use a short-lived, Windows-protected one-use unlock token."#;

#[derive(Default)]
pub struct LaunchOptions {
    pub data_directory: Option<PathBuf>,
    pub password: Option<String>,
    pub unlock_token: Option<PathBuf>,
    pub help: bool,
    /// Internal: run as the update helper (`--apply-update <work> <root> <data>`).
    pub apply_update: Option<Vec<String>>,
}

impl std::fmt::Debug for LaunchOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LaunchOptions [redacted]")
    }
}

impl Drop for LaunchOptions {
    fn drop(&mut self) {
        if let Some(p) = self.password.as_mut() {
            p.zeroize();
        }
    }
}

fn invalid() -> Error {
    Error::user("Invalid launch arguments. Use --help for supported options. No argument values were logged.")
}

fn absolute(p: &str) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p))
}

impl LaunchOptions {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut r = Self::default();
        if args.first().map(String::as_str) == Some("--apply-update") {
            r.apply_update = Some(args[1..].to_vec());
            return Ok(r);
        }
        let mut positional = false;
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            if !positional && arg == "--" {
                positional = true;
            } else if !positional && (arg == "--help" || arg == "-h") {
                r.help = true;
            } else if !positional && matches!(arg, "--data-dir" | "--password" | "--unlock-token") {
                i += 1;
                let value = args.get(i).filter(|v| !v.is_empty()).ok_or_else(invalid)?;
                match arg {
                    "--data-dir" if r.data_directory.is_none() => r.data_directory = Some(absolute(value)),
                    "--unlock-token" if r.unlock_token.is_none() => r.unlock_token = Some(absolute(value)),
                    "--password" => r.set_password(value)?,
                    _ => return Err(invalid()),
                }
            } else {
                if !positional && arg.starts_with("--") {
                    return Err(invalid());
                }
                r.set_password(arg)?;
            }
            i += 1;
        }
        if r.password.is_some() && r.unlock_token.is_some()
            || r.help && (r.password.is_some() || r.unlock_token.is_some() || r.data_directory.is_some())
        {
            return Err(invalid());
        }
        Ok(r)
    }

    fn set_password(&mut self, value: &str) -> Result<()> {
        if self.password.is_some() || !(1..=1024).contains(&value.encode_utf16().count()) || value.contains('\0') {
            return Err(invalid());
        }
        self.password = Some(value.into());
        Ok(())
    }

    /// Takes the password out (it is used once).
    pub fn take_password(&mut self) -> Option<String> {
        self.password.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn parses() {
        let o = LaunchOptions::parse(&a(&["--data-dir", "D", "pw"])).unwrap();
        assert_eq!(o.password.as_deref(), Some("pw"));
        assert!(o.data_directory.is_some());
        assert!(LaunchOptions::parse(&a(&["a", "b"])).is_err());
        assert!(LaunchOptions::parse(&a(&["--bogus"])).is_err());
        assert_eq!(LaunchOptions::parse(&a(&["--", "--weird"])).unwrap().password.as_deref(), Some("--weird"));
        assert!(LaunchOptions::parse(&a(&["--help", "x"])).is_err());
    }
}
