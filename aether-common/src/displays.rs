// SPDX-License-Identifier: GPL-3.0-or-later

//! Where displays are next to each other.
//!
//! Displays sit edge to edge in one space of logical pixels. Dragging one in the settings
//! app only says roughly where it should go; [`arrange`] puts it against the nearest edge
//! of another display, without overlapping any.

use serde::{Deserialize, Serialize};

use crate::Output;

/// How close in logical pixels an edge has to be to line up with another display's.
const ALIGN_DISTANCE: i32 = 120;

/// The least of an edge two displays share, so the pointer can go from one to the other.
const MIN_SHARED_EDGE: i32 = 100;

/// Where a display goes, by its connector's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayPosition {
    pub name: String,
    pub x: i32,
    pub y: i32,
}

/// A display's place in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn overlaps(&self, other: &Rect) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }

    fn at(self, (x, y): (i32, i32)) -> Rect {
        Rect { x, y, ..self }
    }
}

impl From<&Output> for Rect {
    fn from(output: &Output) -> Self {
        Rect {
            x: output.x,
            y: output.y,
            width: output.width,
            height: output.height,
        }
    }
}

/// Lines `wanted` up with the start, center or end of the span `start..start + length`,
/// when it's that close.
fn align(wanted: i32, size: i32, start: i32, length: i32) -> i32 {
    [start, start + (length - size) / 2, start + length - size]
        .into_iter()
        .min_by_key(|aligned| (aligned - wanted).abs())
        .filter(|aligned| (aligned - wanted).abs() <= ALIGN_DISTANCE)
        .unwrap_or(wanted)
}

/// Where along an edge `start..start + length` something `size` long goes, nearest to
/// `wanted`, sharing enough of it.
fn along(wanted: i32, size: i32, start: i32, length: i32) -> i32 {
    let shared = MIN_SHARED_EDGE.min(size).min(length);
    align(wanted, size, start, length).clamp(start - size + shared, start + length - shared)
}

/// Where `moving` goes nearest to where it is: against an edge of one of `others`, and
/// on top of none of them. Without others, that's the origin.
pub fn snap(moving: Rect, others: &[Rect]) -> (i32, i32) {
    if others.is_empty() {
        return (0, 0);
    }

    let candidates = others.iter().flat_map(|other| {
        let x = along(moving.x, moving.width, other.x, other.width);
        let y = along(moving.y, moving.height, other.y, other.height);
        [
            (other.x - moving.width, y),
            (other.x + other.width, y),
            (x, other.y - moving.height),
            (x, other.y + other.height),
        ]
    });

    let distance = |(x, y): (i32, i32)| {
        let (dx, dy) = ((x - moving.x) as i64, (y - moving.y) as i64);
        dx * dx + dy * dy
    };

    candidates
        .filter(|&place| !others.iter().any(|other| moving.at(place).overlaps(other)))
        .min_by_key(|&place| distance(place))
        .unwrap_or((moving.x, moving.y))
}

/// Where every display goes after the one called `name` was dragged to `x`, `y`.
///
/// The others stay where they are, and the whole arrangement starts at the origin.
pub fn arrange(outputs: &[Output], name: &str, x: i32, y: i32) -> Vec<DisplayPosition> {
    let others = outputs
        .iter()
        .filter(|output| output.name != name)
        .map(Rect::from)
        .collect::<Vec<_>>();

    let mut positions = outputs
        .iter()
        .map(|output| {
            let (x, y) = if output.name == name {
                snap(Rect::from(output).at((x, y)), &others)
            } else {
                (output.x, output.y)
            };
            DisplayPosition {
                name: output.name.clone(),
                x,
                y,
            }
        })
        .collect::<Vec<_>>();

    let left = positions.iter().map(|p| p.x).min().unwrap_or_default();
    let top = positions.iter().map(|p| p.y).min().unwrap_or_default();
    for position in &mut positions {
        position.x -= left;
        position.y -= top;
    }

    positions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn output(name: &str, x: i32, y: i32, width: i32, height: i32) -> Output {
        Output {
            name: name.into(),
            x,
            y,
            width,
            height,
            ..Default::default()
        }
    }

    #[test]
    fn snaps_to_the_nearest_edge() {
        let laptop = [rect(0, 0, 1920, 1080)];
        let monitor = rect(0, 0, 1920, 1080);

        // Dropped mostly to the left, a little low: left of it, lined up.
        assert_eq!(snap(monitor.at((-1700, 60)), &laptop), (-1920, 0));
        // Dropped above: on top of it, lined up.
        assert_eq!(snap(monitor.at((100, -900)), &laptop), (0, -1080));
        // Far from lining up, it stays where it was dropped along the edge.
        assert_eq!(snap(monitor.at((2100, 500)), &laptop), (1920, 500));
    }

    #[test]
    fn keeps_enough_of_an_edge_shared() {
        let laptop = [rect(0, 0, 1920, 1080)];
        let monitor = rect(0, 0, 1280, 1024);

        assert_eq!(snap(monitor.at((2500, 1050)), &laptop), (1920, 1080 - 100));
    }

    #[test]
    fn centers_smaller_displays() {
        let laptop = [rect(0, 0, 1920, 1080)];
        let small = rect(0, 0, 1280, 720);

        assert_eq!(snap(small.at((280, -700)), &laptop), (320, -720));
    }

    #[test]
    fn never_overlaps_another_display() {
        let others = [rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)];
        let third = rect(0, 0, 1920, 1080);

        let place = snap(third.at((1800, 100)), &others);
        assert!(!others.iter().any(|other| third.at(place).overlaps(other)));
    }

    #[test]
    fn arrangements_start_at_the_origin() {
        let outputs = [
            output("eDP-1", 0, 0, 1920, 1080),
            output("HDMI-A-1", 1920, 0, 1920, 1080),
        ];

        let positions = arrange(&outputs, "HDMI-A-1", -1800, 30);
        assert_eq!(
            positions,
            [
                DisplayPosition {
                    name: "eDP-1".into(),
                    x: 1920,
                    y: 0
                },
                DisplayPosition {
                    name: "HDMI-A-1".into(),
                    x: 0,
                    y: 0
                },
            ]
        );
    }

    #[test]
    fn one_display_goes_to_the_origin() {
        let outputs = [output("eDP-1", 300, 200, 1920, 1080)];
        assert_eq!(arrange(&outputs, "eDP-1", 50, 50)[0].x, 0);
    }
}
