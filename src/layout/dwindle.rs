// SPDX-License-Identifier: GPL-3.0-or-later

//! The dwindle layout, where a new window takes half of the one that's in use.
//!
//! Layout generators only get to know how many windows there are, so they can't tell
//! which one to split. Instead, a workspace whose layout has [`LABEL`] on it keeps one of
//! these trees, which remembers what was split and how.

/// The label the config API's dwindle generator puts on its root node.
pub const LABEL: &str = "builtin.dwindle";

/// Which way the two halves of a split go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Next to each other.
    Row,
    /// On top of each other.
    Column,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node<T> {
    Leaf(T),
    Split {
        direction: Direction,
        /// How much of the space the first half gets, from 0 to 1.
        ratio: f32,
        halves: Box<[Node<T>; 2]>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tree<T> {
    root: Option<Node<T>>,
}

impl<T> Default for Tree<T> {
    fn default() -> Self {
        Self { root: None }
    }
}

impl<T: Copy + PartialEq> Node<T> {
    /// Removes what `keep` returns false for. The other half of a split takes its place.
    fn retain(self, keep: &impl Fn(T) -> bool) -> Option<Self> {
        match self {
            Node::Leaf(window) => keep(window).then_some(self),
            Node::Split {
                direction,
                ratio,
                halves,
            } => {
                let [first, second] = *halves;
                match (first.retain(keep), second.retain(keep)) {
                    (Some(first), Some(second)) => Some(Node::Split {
                        direction,
                        ratio,
                        halves: Box::new([first, second]),
                    }),
                    (one, None) | (None, one) => one,
                }
            }
        }
    }

    /// Splits `target`, which has a size of `width`x`height` if this node does,
    /// along its longer side. The new window gets the second half.
    fn split(&mut self, target: T, new: T, width: f32, height: f32) -> bool {
        match self {
            Node::Leaf(window) if *window == target => {
                *self = Node::Split {
                    direction: if width >= height {
                        Direction::Row
                    } else {
                        Direction::Column
                    },
                    ratio: 0.5,
                    halves: Box::new([Node::Leaf(target), Node::Leaf(new)]),
                };
                true
            }
            Node::Leaf(_) => false,
            Node::Split {
                direction,
                ratio,
                halves,
            } => {
                let sizes = match direction {
                    Direction::Row => [(width * *ratio, height), (width * (1.0 - *ratio), height)],
                    Direction::Column => {
                        [(width, height * *ratio), (width, height * (1.0 - *ratio))]
                    }
                };
                halves
                    .iter_mut()
                    .zip(sizes)
                    .any(|(half, (width, height))| half.split(target, new, width, height))
            }
        }
    }

    fn for_each_window(&mut self, func: &mut impl FnMut(&mut T)) {
        match self {
            Node::Leaf(window) => func(window),
            Node::Split { halves, .. } => {
                for half in halves.iter_mut() {
                    half.for_each_window(func);
                }
            }
        }
    }

    fn collect_windows(&self, windows: &mut Vec<T>) {
        match self {
            Node::Leaf(window) => windows.push(*window),
            Node::Split { halves, .. } => {
                for half in halves.iter() {
                    half.collect_windows(windows);
                }
            }
        }
    }

    fn ratios<'a>(&'a mut self, ratios: &mut Vec<&'a mut f32>) {
        if let Node::Split { ratio, halves, .. } = self {
            ratios.push(ratio);
            for half in halves.iter_mut() {
                half.ratios(ratios);
            }
        }
    }
}

impl<T: Copy + PartialEq> Tree<T> {
    pub fn root(&self) -> Option<&Node<T>> {
        self.root.as_ref()
    }

    /// The windows in the order they're laid out.
    pub fn windows(&self) -> Vec<T> {
        let mut windows = Vec::new();
        if let Some(root) = &self.root {
            root.collect_windows(&mut windows);
        }
        windows
    }

    /// Makes the tree have exactly `windows`.
    ///
    /// The first new one splits the first of `recent`, the most recently used windows,
    /// that's in the tree. Any others split the one before them.
    pub fn update(&mut self, windows: &[T], recent: &[T], (width, height): (f32, f32)) {
        self.root = self
            .root
            .take()
            .and_then(|root| root.retain(&|window| windows.contains(&window)));

        let mut present = self.windows();
        let mut target = recent
            .iter()
            .copied()
            .find(|window| present.contains(window))
            .or_else(|| present.last().copied());

        for &window in windows {
            if present.contains(&window) {
                continue;
            }
            match (&mut self.root, target) {
                (Some(root), Some(target)) => {
                    root.split(target, window, width, height);
                }
                _ => self.root = Some(Node::Leaf(window)),
            }
            present.push(window);
            target = Some(window);
        }
    }

    /// Puts two windows in each other's place. One of them can be in another tree.
    pub fn swap(&mut self, a: T, b: T) {
        if let Some(root) = &mut self.root {
            root.for_each_window(&mut |window| {
                if *window == a {
                    *window = b;
                } else if *window == b {
                    *window = a;
                }
            });
        }
    }

    /// Sets how the splits are divided, from the outside in and the first half first.
    ///
    /// This does nothing if that's not as many as there are splits.
    pub fn set_ratios(&mut self, new: &[f32]) {
        let mut ratios = Vec::new();
        if let Some(root) = &mut self.root {
            root.ratios(&mut ratios);
        }
        if ratios.len() == new.len() {
            for (ratio, new) in ratios.into_iter().zip(new) {
                *ratio = new.clamp(0.01, 0.99);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: (f32, f32) = (1920.0, 1040.0);

    fn leaf(window: u32) -> Node<u32> {
        Node::Leaf(window)
    }

    fn split(direction: Direction, first: Node<u32>, second: Node<u32>) -> Node<u32> {
        Node::Split {
            direction,
            ratio: 0.5,
            halves: Box::new([first, second]),
        }
    }

    use Direction::{Column, Row};

    #[test]
    fn opening_one_after_another_dwindles() {
        let mut tree = Tree::default();
        tree.update(&[1], &[1], AREA);
        assert_eq!(tree.root(), Some(&leaf(1)));
        tree.update(&[1, 2], &[2, 1], AREA);
        tree.update(&[1, 2, 3], &[3, 2, 1], AREA);
        tree.update(&[1, 2, 3, 4], &[4, 3, 2, 1], AREA);
        let expected = split(
            Row,
            leaf(1),
            split(Column, leaf(2), split(Row, leaf(3), leaf(4))),
        );
        assert_eq!(tree.root(), Some(&expected));

        // Which is also what comes out of having them all at once.
        let mut at_once = Tree::default();
        at_once.update(&[1, 2, 3, 4], &[], AREA);
        assert_eq!(at_once, tree);
    }

    #[test]
    fn the_window_in_use_is_split() {
        let mut tree = Tree::default();
        tree.update(&[1, 2], &[2, 1], AREA);
        // 1 is focused when 3 opens, and 3 gets the focus right away.
        tree.update(&[1, 2, 3], &[3, 1, 2], AREA);
        assert_eq!(
            tree.root(),
            Some(&split(Row, split(Column, leaf(1), leaf(3)), leaf(2)))
        );
        assert_eq!(tree.windows(), [1, 3, 2]);
    }

    #[test]
    fn closing_gives_the_space_to_the_other_half() {
        let mut tree = Tree::default();
        tree.update(&[1, 2], &[2, 1], AREA);
        tree.update(&[1, 2, 3], &[3, 1, 2], AREA);
        tree.set_ratios(&[0.7, 0.4]);
        tree.update(&[1, 2], &[1, 2], AREA);
        assert_eq!(tree.windows(), [1, 2]);
        assert!(matches!(tree.root(), Some(Node::Split { ratio, .. }) if *ratio == 0.7));

        tree.update(&[], &[], AREA);
        assert_eq!(tree.root(), None);
    }

    #[test]
    fn splits_follow_resized_shapes() {
        let mut tree = Tree::default();
        tree.update(&[1, 2], &[2, 1], AREA);
        // 1 is wider than it's tall now.
        tree.set_ratios(&[0.7]);
        tree.update(&[1, 2, 3], &[3, 1, 2], AREA);
        let Some(Node::Split { ratio, halves, .. }) = tree.root() else {
            panic!("not split");
        };
        assert_eq!(*ratio, 0.7);
        assert_eq!(halves[0], split(Row, leaf(1), leaf(3)));
    }

    #[test]
    fn swapping() {
        let mut tree = Tree::default();
        tree.update(&[1, 2, 3], &[], AREA);
        tree.swap(1, 3);
        assert_eq!(tree.windows(), [3, 2, 1]);
        // The order the windows come in doesn't matter.
        tree.update(&[1, 2, 3], &[], AREA);
        assert_eq!(tree.windows(), [3, 2, 1]);
        // With one from another workspace.
        tree.swap(2, 9);
        assert_eq!(tree.windows(), [3, 9, 1]);
    }

    #[test]
    fn ratios_have_to_match() {
        let mut tree = Tree::default();
        tree.update(&[1, 2], &[], AREA);
        let before = tree.clone();
        tree.set_ratios(&[0.2, 0.3]);
        assert_eq!(tree, before);
    }
}
