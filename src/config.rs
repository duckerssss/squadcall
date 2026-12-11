//! User configuration and on-disk paths.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Room ID of the "squad" room that the tray icon calls with one click.
    pub squad_room: Option<String>,
    /// Notify when at least this many other people are in the squad call.
    pub notify_threshold: usize,
    /// Element Call web app used for the call window.
    pub element_call_url: String,
    /// Browser binary used to show the call window (Chromium-based, needs WebRTC).
    pub browser: String,
    /// Start the browser with its own profile instead of reusing the running
    /// one (more RAM, but isolated).
    pub separate_profile: bool,
    /// Voice calls without a browser; video/screen share switches to the window.
    pub native_voice: bool,
    /// In-game voice overlay (see ui/overlay_config.rs for all keys).
    pub overlay: crate::ui::overlay_config::OverlayConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            squad_room: None,
            notify_threshold: 2,
            element_call_url: "https://call.element.io/room".to_owned(),
            browser: "chromium".to_owned(),
            separate_profile: true,
            native_voice: true,
            overlay: Default::default(),
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_dir().join("config.json");
        match std::fs::read_to_string(&path) {
            Ok(s) => serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("config.json"), serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir().expect("no config dir").join("squadcall")
}

pub fn data_dir() -> PathBuf {
    dirs::data_dir().expect("no data dir").join("squadcall")
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir().expect("no cache dir").join("squadcall")
}

pub fn control_socket() -> PathBuf {
    dirs::runtime_dir().unwrap_or_else(std::env::temp_dir).join("squadcall.sock")
}
