// SPDX-License-Identifier: GPL-3.0-or-later

//! What was on and off in the shell, kept for the next time the session starts.
//!
//! What's not here is kept by whatever is in charge of it, like NetworkManager for Wi-Fi.

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};
use tracing::error;

/// The file this is in, in the config directory.
const FILE: &str = "session.toml";

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedSession {
    pub night_light: bool,
    pub do_not_disturb: bool,
    pub stay_awake: bool,
    /// Nothing if it was never turned on or off from the shell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bluetooth: Option<bool>,
}

impl SavedSession {
    /// Reads what was saved. Without a valid file, everything is off.
    pub fn read(config_dir: &Path) -> Self {
        let path = config_dir.join(FILE);
        let Ok(contents) = fs::read_to_string(&path) else {
            return Self::default();
        };
        toml::from_str(&contents).unwrap_or_else(|err| {
            error!("Failed to parse {}: {err}", path.display());
            Self::default()
        })
    }

    pub fn write(&self, config_dir: &Path) {
        let path = config_dir.join(FILE);
        let written = toml::to_string(self)
            .map_err(anyhow::Error::from)
            .and_then(|contents| Ok(fs::write(&path, contents)?));
        if let Err(err) = written {
            error!("Failed to write {}: {err}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let dir = std::env::temp_dir().join(format!("aether-session-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(SavedSession::read(&dir), SavedSession::default());

        for bluetooth in [None, Some(false)] {
            let session = SavedSession {
                night_light: true,
                bluetooth,
                ..Default::default()
            };
            session.write(&dir);
            assert_eq!(SavedSession::read(&dir), session);
        }

        fs::remove_dir_all(dir).unwrap();
    }
}
