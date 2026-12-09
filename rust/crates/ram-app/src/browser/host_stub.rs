//! Non-Windows stand-in: account browsers need Microsoft Edge WebView2.

use std::path::Path;

use futures::channel::mpsc;
use ram_core::{Error, Result};

use super::HostEvent;

pub struct Host;

const UNSUPPORTED: &str = "Account browsers use Microsoft Edge WebView2 and are only available on Windows.";

impl Host {
    pub async fn create(_parent: isize, _user_data: &Path, _profile: &str, _private: bool, _events: mpsc::UnboundedSender<HostEvent>) -> Result<Host> {
        Err(Error::user(UNSUPPORTED))
    }
    pub fn set_bounds(&self, _x: i32, _y: i32, _w: i32, _h: i32) {}
    pub fn set_visible(&self, _visible: bool) {}
    pub fn focus(&self) {}
    pub fn navigate(&self, _url: &str) {}
    pub fn source(&self) -> String {
        String::new()
    }
    pub fn open_dev_tools(&self) {}
    pub fn execute(&self, _script: &str) -> impl std::future::Future<Output = Result<String>> + use<> {
        async { Err(Error::user(UNSUPPORTED)) }
    }
    pub fn add_script(&self, _script: &str) -> impl std::future::Future<Output = Result<String>> + use<> {
        async { Err(Error::user(UNSUPPORTED)) }
    }
    pub fn remove_script(&self, _id: &str) {}
    pub fn read_session(&self) -> impl std::future::Future<Output = Result<String>> + use<> {
        async { Err(Error::MissingSession) }
    }
    pub async fn restore_session(&self, _cookie: String) -> Result<()> {
        Ok(())
    }
    pub async fn clear_session(&self) -> Result<()> {
        Ok(())
    }
}
