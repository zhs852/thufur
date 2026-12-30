use std::{cmp::Ordering, collections::BTreeSet};

type Link = Option<Box<Node>>;
type Key = (u64, u32);

struct Node {
    key: Key,
    last: u64,
    maximum: u64,
    height: u8,
    left: Link,
    right: Link,
}

fn height(link: &Link) -> u8 {
    link.as_ref().map_or(0, |node| node.height)
}

impl Node {
    fn update(&mut self) {
        self.height = 1 + height(&self.left).max(height(&self.right));
        self.maximum = self
            .last
            .max(self.left.as_ref().map_or(0, |node| node.maximum))
            .max(self.right.as_ref().map_or(0, |node| node.maximum));
    }

    fn rotate_left(mut self: Box<Self>) -> Box<Self> {
        let mut right = self.right.take().unwrap();
        self.right = right.left.take();
        self.update();
        right.left = Some(self);
        right.update();
        right
    }

    fn rotate_right(mut self: Box<Self>) -> Box<Self> {
        let mut left = self.left.take().unwrap();
        self.left = left.right.take();
        self.update();
        left.right = Some(self);
        left.update();
        left
    }

    fn balance(mut self: Box<Self>) -> Box<Self> {
        self.update();
        if height(&self.left) > height(&self.right) + 1 {
            let left = self.left.take().unwrap();
            self.left = Some(if height(&left.right) > height(&left.left) {
                left.rotate_left()
            } else {
                left
            });
            return self.rotate_right();
        }
        if height(&self.right) > height(&self.left) + 1 {
            let right = self.right.take().unwrap();
            self.right = Some(if height(&right.left) > height(&right.right) {
                right.rotate_right()
            } else {
                right
            });
            return self.rotate_left();
        }
        self
    }

    fn insert(link: Link, key: Key, last: u64) -> Box<Self> {
        let Some(mut node) = link else {
            return Box::new(Self {
                key,
                last,
                maximum: last,
                height: 1,
                left: None,
                right: None,
            });
        };
        match key.cmp(&node.key) {
            Ordering::Less => node.left = Some(Self::insert(node.left.take(), key, last)),
            Ordering::Greater => node.right = Some(Self::insert(node.right.take(), key, last)),
            Ordering::Equal => node.last = node.last.max(last),
        }
        node.balance()
    }

    fn first(mut self: Box<Self>) -> (Box<Self>, Link) {
        if let Some(left) = self.left.take() {
            let (first, remaining) = left.first();
            self.left = remaining;
            (first, Some(self.balance()))
        } else {
            let right = self.right.take();
            (self, right)
        }
    }

    fn remove(link: Link, key: Key) -> Link {
        let mut node = link?;
        match key.cmp(&node.key) {
            Ordering::Less => node.left = Self::remove(node.left.take(), key),
            Ordering::Greater => node.right = Self::remove(node.right.take(), key),
            Ordering::Equal => {
                let (left, right) = (node.left.take(), node.right.take());
                let Some(right) = right else { return left };
                let (mut successor, right) = right.first();
                successor.left = left;
                successor.right = right;
                node = successor;
            }
        }
        Some(node.balance())
    }

    fn visit(
        link: &Link,
        first: u64,
        last: u64,
        seen: &mut BTreeSet<u32>,
        action: &mut impl FnMut(u32) -> bool,
    ) -> bool {
        let Some(node) = link else { return true };
        if node.maximum < first {
            return true;
        }
        if !Self::visit(&node.left, first, last, seen, action) {
            return false;
        }
        if node.key.0 > last {
            return true;
        }
        if node.last >= first && seen.insert(node.key.1) && !action(node.key.1) {
            return false;
        }
        Self::visit(&node.right, first, last, seen, action)
    }
}

/// An overlap index of ranges by the ID that maps them: keys are (first, id),
/// repeated keys keep the union and removal drops the key. Visits report each
/// matching ID once.
#[derive(Default)]
pub struct Index {
    root: Link,
}

impl Index {
    pub fn insert(&mut self, first: u64, last: u64, id: u32) -> bool {
        if first > last {
            return false;
        }
        self.root = Some(Node::insert(self.root.take(), (first, id), last));
        true
    }
    pub fn remove(&mut self, first: u64, id: u32) {
        self.root = Node::remove(self.root.take(), (first, id));
    }
    pub fn visit(&self, first: u64, last: u64, mut action: impl FnMut(u32) -> bool) -> u32 {
        if first > last {
            return 0;
        }
        let mut seen = BTreeSet::new();
        Node::visit(&self.root, first, last, &mut seen, &mut action);
        seen.len() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(link: &Link, low: Option<Key>, high: Option<Key>) -> (u8, u64) {
        let Some(node) = link else { return (0, 0) };
        assert!(low.is_none_or(|low| low < node.key));
        assert!(high.is_none_or(|high| node.key < high));
        let (lh, lm) = check(&node.left, low, Some(node.key));
        let (rh, rm) = check(&node.right, Some(node.key), high);
        assert!(lh.abs_diff(rh) <= 1);
        assert_eq!(node.height, 1 + lh.max(rh));
        assert_eq!(node.maximum, node.last.max(lm).max(rm));
        (node.height, node.maximum)
    }

    #[test]
    fn overlaps_survive_remapping_with_balanced_bounds() {
        let mut index = Index::default();
        let mut expected = std::collections::BTreeMap::new();
        // Ordered allocations exercise rotations; overlapping aliases and
        // removals check subtree maxima independently of traversal order.
        for id in 0..96 {
            let first = u64::from(id) * 16;
            let last = first + if id % 5 == 0 { 160 } else { 15 };
            assert!(index.insert(first, last, id));
            expected.insert((first, id), last);
            check(&index.root, None, None);
        }
        for id in (0..96).step_by(3) {
            index.remove(u64::from(id) * 16, id);
            expected.remove(&(u64::from(id) * 16, id));
            check(&index.root, None, None);
        }
        for first in (0..1600).step_by(47) {
            let last = first + 31;
            let mut actual = BTreeSet::new();
            let count = index.visit(first, last, |id| actual.insert(id));
            let reference: BTreeSet<_> = expected
                .iter()
                .filter(|&(&(start, _), &end)| start <= last && end >= first)
                .map(|(&(_, id), _)| id)
                .collect();
            assert_eq!(actual, reference);
            assert_eq!(count as usize, reference.len());
        }
    }
}
