// SPDX-License-Identifier: GPL-3.0-or-later

//! Where displays were put in the settings app and their scale, kept for the next time they're connected.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use aether_common::displays::Rect;
use serde::{Deserialize, Serialize};
use tracing::error;

/// The file the positions are in, in the config directory.
const FILE: &str = "displays.toml";

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedDisplays {
    /// Where each display goes, by its connector's name, in logical pixels.
    #[serde(default)]
    pub positions: BTreeMap<String, [i32; 2]>,
    /// How large each display shows things, by its connector's name.
    #[serde(default)]
    pub scales: BTreeMap<String, f32>,
}

fn path(config_dir: &Path) -> PathBuf {
    config_dir.join(FILE)
}

impl SavedDisplays {
    /// Reads the positions. Without a valid file, there are none.
    pub fn read(config_dir: &Path) -> Self {
        fs::read_to_string(path(config_dir))
            .ok()
            .and_then(|contents| toml::from_str(&contents).ok())
            .unwrap_or_default()
    }

    pub fn write(&self, config_dir: &Path) {
        let path = path(config_dir);
        let written = toml::to_string(self)
            .map_err(anyhow::Error::from)
            .and_then(|contents| Ok(fs::write(&path, contents)?));
        if let Err(err) = written {
            error!("Failed to write {}: {err}", path.display());
        }
    }

    /// Where the displays `now` go, by their names, for the ones with somewhere saved.
    ///
    /// That's nothing when it would put any on top of each other, which happens when
    /// they were saved with other displays than these.
    pub fn places(&self, now: &[(String, Rect)]) -> Vec<(String, (i32, i32))> {
        let placed = now
            .iter()
            .map(|(name, rect)| {
                let [x, y] = self
                    .positions
                    .get(name)
                    .copied()
                    .unwrap_or([rect.x, rect.y]);
                Rect { x, y, ..*rect }
            })
            .collect::<Vec<_>>();

        let overlapping = placed
            .iter()
            .enumerate()
            .any(|(i, rect)| placed[i + 1..].iter().any(|other| rect.overlaps(other)));
        if overlapping {
            return Vec::new();
        }

        now.iter()
            .filter_map(|(name, _)| {
                let [x, y] = *self.positions.get(name)?;
                Some((name.clone(), (x, y)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32) -> Rect {
        Rect {
            x,
            y,
            width: 1920,
            height: 1080,
        }
    }

    fn saved(positions: &[(&str, [i32; 2])]) -> SavedDisplays {
        SavedDisplays {
            positions: positions
                .iter()
                .map(|(name, pos)| (name.to_string(), *pos))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn saved_displays_go_where_they_were() {
        let saved = saved(&[("eDP-1", [1920, 0]), ("HDMI-A-1", [0, 0])]);
        let now = [
            ("eDP-1".to_owned(), rect(0, 0)),
            ("HDMI-A-1".to_owned(), rect(1920, 0)),
        ];

        assert_eq!(
            saved.places(&now),
            [
                ("eDP-1".to_owned(), (1920, 0)),
                ("HDMI-A-1".to_owned(), (0, 0))
            ]
        );
    }

    #[test]
    fn others_stay_unless_they_would_overlap() {
        // Saved with a monitor on the left, now another on the right.
        let saved = saved(&[("eDP-1", [1920, 0]), ("HDMI-A-1", [0, 0])]);
        let now = [
            ("eDP-1".to_owned(), rect(0, 0)),
            ("DP-1".to_owned(), rect(1920, 0)),
        ];
        assert!(saved.places(&now).is_empty());

        let now = [
            ("eDP-1".to_owned(), rect(0, 0)),
            ("DP-1".to_owned(), rect(-1920, 0)),
        ];
        assert_eq!(saved.places(&now), [("eDP-1".to_owned(), (1920, 0))]);
    }

    #[test]
    fn round_trips() {
        let dir = std::env::temp_dir().join(format!("aether-displays-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let mut positions = saved(&[("HDMI-A-1", [-1920, 40])]);
        positions.scales.insert("eDP-1".to_owned(), 1.25);
        positions.write(&dir);
        assert_eq!(SavedDisplays::read(&dir), positions);

        fs::remove_dir_all(dir).unwrap();
    }
}
