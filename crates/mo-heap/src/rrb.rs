#![forbid(unsafe_code)]

use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Index;
use std::rc::Rc;

use crate::{HeapError, LocalBudget, OBJECT_OVERHEAD};

const WIDTH: usize = 32;

type Link<T> = Rc<Node<T>>;

#[derive(Clone)]
pub struct MoList<T> {
    root: Option<Link<T>>,
}

pub(crate) struct Charge {
    budget: Rc<LocalBudget>,
    bytes: Cell<usize>,
}

impl Charge {
    pub(crate) fn new(budget: &Rc<LocalBudget>, bytes: usize) -> Result<Self, HeapError> {
        budget.charge(bytes)?;
        budget.record_alloc();
        Ok(Self {
            budget: Rc::clone(budget),
            bytes: Cell::new(bytes),
        })
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes.get()
    }

    pub(crate) fn reserve(&self, bytes: usize) -> Result<Self, HeapError> {
        self.budget.charge(bytes)?;
        Ok(Self {
            budget: Rc::clone(&self.budget),
            bytes: Cell::new(bytes),
        })
    }

    pub(crate) fn merge(&self, other: Self) {
        self.bytes.set(self.bytes.get() + other.bytes.replace(0));
    }

    pub(crate) fn shrink(&self, released: usize) {
        self.bytes.set(self.bytes.get() - released);
        self.budget.release(released);
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.budget.release(self.bytes.get());
    }
}

#[derive(Clone)]
struct Child<T> {
    node: Link<T>,
    end: usize,
}

#[derive(Clone)]
enum Items<T> {
    Leaf(VecDeque<T>),
    Branch(Vec<Child<T>>),
}

struct Node<T> {
    charge: Rc<Charge>,
    height: u8,
    items: Items<T>,
}

impl<T: Clone> Clone for Node<T> {
    fn clone(&self) -> Self {
        Self {
            charge: Rc::clone(&self.charge),
            height: self.height,
            items: self.items.clone(),
        }
    }
}

impl<T> Node<T> {
    fn len(&self) -> usize {
        match &self.items {
            Items::Leaf(items) => items.len(),
            Items::Branch(children) => children.last().map_or(0, |last| last.end),
        }
    }

    fn leaf(budget: &Rc<LocalBudget>, items: VecDeque<T>) -> Result<Link<T>, HeapError> {
        let bytes = OBJECT_OVERHEAD + items.len() * size_of::<T>();
        let charge = Rc::new(Charge::new(budget, bytes)?);
        Ok(Rc::new(Self {
            charge,
            height: 0,
            items: Items::Leaf(items),
        }))
    }

    fn branch(budget: &Rc<LocalBudget>, nodes: Vec<Link<T>>) -> Result<Link<T>, HeapError> {
        let bytes = OBJECT_OVERHEAD + nodes.len() * size_of::<Child<T>>();
        let charge = Rc::new(Charge::new(budget, bytes)?);
        let height = nodes.first().map_or(1, |child| child.height + 1);
        let mut end = 0;
        let children = nodes
            .into_iter()
            .map(|node| {
                end += node.len();
                Child { node, end }
            })
            .collect();
        Ok(Rc::new(Self {
            charge,
            height,
            items: Items::Branch(children),
        }))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum End {
    Front,
    Back,
}

impl<T> Default for MoList<T> {
    fn default() -> Self {
        Self { root: None }
    }
}

impl<T> MoList<T> {
    pub fn len(&self) -> usize {
        self.root.as_ref().map_or(0, |node| node.len())
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub fn front(&self) -> Option<&T> {
        self.get(0)
    }

    pub fn back(&self) -> Option<&T> {
        self.len().checked_sub(1).and_then(|last| self.get(last))
    }

    pub fn get(&self, mut index: usize) -> Option<&T> {
        let mut node = self.root.as_deref()?;
        loop {
            match &node.items {
                Items::Leaf(items) => return items.get(index),
                Items::Branch(children) => {
                    let child = children.partition_point(|child| child.end <= index);
                    index -= child.checked_sub(1).map_or(0, |prev| children[prev].end);
                    node = &children.get(child)?.node;
                }
            }
        }
    }

    pub(crate) fn find_from(
        &self,
        start: usize,
        mut predicate: impl FnMut(&T) -> bool,
    ) -> Option<usize> {
        find_from(self.root.as_deref()?, start, &mut predicate)
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            work: self.root.as_deref().into_iter().map(Visit::Node).collect(),
            remaining: self.len(),
        }
    }

    pub(crate) fn from_items(
        budget: &Rc<LocalBudget>,
        items: impl IntoIterator<Item = T>,
    ) -> Result<Self, HeapError> {
        let mut items = items.into_iter().peekable();
        let mut nodes = Vec::new();
        while items.peek().is_some() {
            nodes.push(Node::leaf(budget, items.by_ref().take(WIDTH).collect())?);
        }
        while nodes.len() > 1 {
            let mut parents = Vec::with_capacity(nodes.len().div_ceil(WIDTH));
            let mut children = nodes.into_iter().peekable();
            while children.peek().is_some() {
                parents.push(Node::branch(
                    budget,
                    children.by_ref().take(WIDTH).collect(),
                )?);
            }
            nodes = parents;
        }
        Ok(Self { root: nodes.pop() })
    }

    pub(crate) fn drain_unique(&mut self, mut drain: impl FnMut(T)) {
        let mut work = Vec::new();
        work.extend(self.root.take());
        while let Some(node) = work.pop() {
            if let Ok(node) = Rc::try_unwrap(node) {
                match node.items {
                    Items::Leaf(items) => items.into_iter().for_each(&mut drain),
                    Items::Branch(children) => {
                        work.extend(children.into_iter().map(|child| child.node))
                    }
                }
            }
        }
    }
}

impl<T: Clone> MoList<T> {
    pub(crate) fn push(
        &mut self,
        budget: &Rc<LocalBudget>,
        end: End,
        item: T,
    ) -> Result<(), HeapError> {
        if let Some(root) = &mut self.root
            && edge_has_room(root, end)
        {
            return push_into(root, budget, end, item);
        }
        let leaf = Self {
            root: Some(Node::leaf(budget, VecDeque::from([item]))?),
        };
        let joined = match end {
            End::Front => leaf.concat(budget, self)?,
            End::Back => self.concat(budget, &leaf)?,
        };
        *self = joined;
        Ok(())
    }

    pub(crate) fn set(
        &mut self,
        budget: &Rc<LocalBudget>,
        index: usize,
        item: T,
    ) -> Result<(), HeapError> {
        if let Some(root) = &mut self.root
            && index < root.len()
        {
            set_at(root, budget, index, item)?;
        }
        Ok(())
    }

    pub(crate) fn remove(
        &mut self,
        budget: &Rc<LocalBudget>,
        index: usize,
    ) -> Result<(), HeapError> {
        if let Some(root) = &mut self.root
            && index < root.len()
        {
            if root.len() == 1 {
                self.root = None;
            } else {
                remove_at(root, budget, index)?;
                collapse_root(root);
            }
        }
        Ok(())
    }

    pub(crate) fn slice(
        &self,
        budget: &Rc<LocalBudget>,
        start: usize,
        count: usize,
    ) -> Result<Self, HeapError> {
        if count == 0 {
            return Ok(Self::default());
        }
        let Some(root) = &self.root else {
            return Ok(Self::default());
        };
        let mut root = cut(root, budget, start, start + count)?;
        collapse_root(&mut root);
        Ok(Self { root: Some(root) })
    }

    pub(crate) fn retain_range(
        &mut self,
        budget: &Rc<LocalBudget>,
        start: usize,
        count: usize,
    ) -> Result<(), HeapError> {
        if count == 0 {
            self.root = None;
        } else if let Some(root) = &mut self.root {
            let end = start + count;
            if cut_path_unique(root, start, end) {
                cut_in_place(root, start, end);
                collapse_root(root);
            } else {
                *self = self.slice(budget, start, count)?;
            }
        }
        Ok(())
    }

    pub(crate) fn reverse(&mut self, budget: &Rc<LocalBudget>) -> Result<(), HeapError> {
        if let Some(root) = &mut self.root {
            if tree_unique(root) {
                reverse_in_place(root);
            } else {
                *self = Self::from_items(budget, self.iter().rev().cloned())?;
            }
        }
        Ok(())
    }

    pub(crate) fn concat(&self, budget: &Rc<LocalBudget>, right: &Self) -> Result<Self, HeapError> {
        let (Some(left), Some(right)) = (&self.root, &right.root) else {
            return Ok(Self {
                root: self.root.as_ref().or(right.root.as_ref()).cloned(),
            });
        };
        let (left, right) = join(left, right, budget)?;
        let root = match right {
            Some(right) => Node::branch(budget, vec![left, right])?,
            None => left,
        };
        Ok(Self { root: Some(root) })
    }
}

fn find_from<T>(
    node: &Node<T>,
    start: usize,
    predicate: &mut impl FnMut(&T) -> bool,
) -> Option<usize> {
    match &node.items {
        Items::Leaf(items) => items
            .iter()
            .skip(start)
            .position(predicate)
            .map(|index| start + index),
        Items::Branch(children) => {
            let first = children.partition_point(|child| child.end <= start);
            let mut before = first.checked_sub(1).map_or(0, |prev| children[prev].end);
            for child in &children[first..] {
                if let Some(index) = find_from(&child.node, start.saturating_sub(before), predicate)
                {
                    return Some(before + index);
                }
                before = child.end;
            }
            None
        }
    }
}

fn collapse_root<T>(root: &mut Link<T>) {
    while let Items::Branch(children) = &root.items {
        if children.len() != 1 {
            break;
        }
        *root = Rc::clone(&children[0].node);
    }
}

fn tree_unique<T>(link: &Link<T>) -> bool {
    Rc::strong_count(link) == 1
        && match &link.items {
            Items::Leaf(_) => true,
            Items::Branch(children) => children.iter().all(|child| tree_unique(&child.node)),
        }
}

fn reverse_in_place<T>(link: &mut Link<T>) {
    let Some(node) = Rc::get_mut(link) else {
        unreachable!("tree_unique checked every node");
    };
    match &mut node.items {
        Items::Leaf(items) => items.make_contiguous().reverse(),
        Items::Branch(children) => {
            children.reverse();
            let mut end = 0;
            for child in children {
                reverse_in_place(&mut child.node);
                end += child.node.len();
                child.end = end;
            }
        }
    }
}

fn cut_path_unique<T>(link: &Link<T>, start: usize, end: usize) -> bool {
    if start == 0 && end == link.len() {
        return true;
    }
    if Rc::strong_count(link) != 1 {
        return false;
    }
    let Items::Branch(children) = &link.items else {
        return true;
    };
    let mut before = 0;
    for child in children {
        if start < child.end
            && before < end
            && !cut_path_unique(
                &child.node,
                start.saturating_sub(before),
                end.min(child.end) - before,
            )
        {
            return false;
        }
        before = child.end;
    }
    true
}

fn cut_in_place<T>(link: &mut Link<T>, start: usize, end: usize) {
    if start == 0 && end == link.len() {
        return;
    }
    let Some(node) = Rc::get_mut(link) else {
        unreachable!("cut_path_unique checked both boundary paths");
    };
    let released = match &mut node.items {
        Items::Leaf(items) => {
            let count = items.len() - (end - start);
            items.truncate(end);
            items.drain(..start);
            count * size_of::<T>()
        }
        Items::Branch(children) => {
            let old_len = children.len();
            let (mut before, mut kept) = (0, 0);
            children.retain_mut(|child| {
                let child_end = child.end;
                let keep = start < child_end && before < end;
                if keep {
                    cut_in_place(
                        &mut child.node,
                        start.saturating_sub(before),
                        end.min(child_end) - before,
                    );
                    kept += child.node.len();
                    child.end = kept;
                }
                before = child_end;
                keep
            });
            (old_len - children.len()) * size_of::<Child<T>>()
        }
    };
    node.charge.shrink(released);
}

fn edge_has_room<T>(mut node: &Node<T>, end: End) -> bool {
    loop {
        match &node.items {
            Items::Leaf(items) => return items.len() < WIDTH,
            Items::Branch(children) => node = &children[edge_index(children.len(), end)].node,
        }
    }
}

fn edge_index(len: usize, end: End) -> usize {
    match end {
        End::Front => 0,
        End::Back => len - 1,
    }
}

fn edit_node<T: Clone>(
    link: &mut Link<T>,
    budget: &Rc<LocalBudget>,
    extra: usize,
    edit: impl FnOnce(&mut Node<T>) -> Result<(), HeapError>,
) -> Result<(), HeapError> {
    if let Some(node) = Rc::get_mut(link) {
        if extra == 0 {
            return edit(node);
        }
        let extra = node.charge.reserve(extra)?;
        edit(node)?;
        node.charge.merge(extra);
        return Ok(());
    }
    let charge = Charge::new(budget, link.charge.bytes.get() + extra)?;
    let mut copy = Rc::clone(link);
    let node = Rc::make_mut(&mut copy);
    node.charge = Rc::new(charge);
    edit(node)?;
    *link = copy;
    Ok(())
}

fn push_into<T: Clone>(
    link: &mut Link<T>,
    budget: &Rc<LocalBudget>,
    end: End,
    item: T,
) -> Result<(), HeapError> {
    let extra = if link.height == 0 { size_of::<T>() } else { 0 };
    edit_node(link, budget, extra, |node| {
        match &mut node.items {
            Items::Leaf(items) => match end {
                End::Front => items.push_front(item),
                End::Back => items.push_back(item),
            },
            Items::Branch(children) => {
                let index = edge_index(children.len(), end);
                push_into(&mut children[index].node, budget, end, item)?;
                for child in &mut children[index..] {
                    child.end += 1;
                }
            }
        }
        Ok(())
    })
}

fn set_at<T: Clone>(
    link: &mut Link<T>,
    budget: &Rc<LocalBudget>,
    index: usize,
    item: T,
) -> Result<(), HeapError> {
    edit_node(link, budget, 0, |node| {
        match &mut node.items {
            Items::Leaf(items) => items[index] = item,
            Items::Branch(children) => {
                let child = children.partition_point(|child| child.end <= index);
                let before = child.checked_sub(1).map_or(0, |prev| children[prev].end);
                set_at(&mut children[child].node, budget, index - before, item)?;
            }
        }
        Ok(())
    })
}

fn remove_at<T: Clone>(
    link: &mut Link<T>,
    budget: &Rc<LocalBudget>,
    index: usize,
) -> Result<(), HeapError> {
    edit_node(link, budget, 0, |node| {
        let released = match &mut node.items {
            Items::Leaf(items) => {
                items.remove(index);
                size_of::<T>()
            }
            Items::Branch(children) => {
                let child = children.partition_point(|child| child.end <= index);
                let before = child.checked_sub(1).map_or(0, |prev| children[prev].end);
                let released = if children[child].node.len() == 1 {
                    children.remove(child);
                    size_of::<Child<T>>()
                } else {
                    remove_at(&mut children[child].node, budget, index - before)?;
                    0
                };
                for entry in &mut children[child..] {
                    entry.end -= 1;
                }
                released
            }
        };
        node.charge.shrink(released);
        Ok(())
    })
}

fn cut<T: Clone>(
    node: &Link<T>,
    budget: &Rc<LocalBudget>,
    start: usize,
    end: usize,
) -> Result<Link<T>, HeapError> {
    if start == 0 && end == node.len() {
        return Ok(Rc::clone(node));
    }
    match &node.items {
        Items::Leaf(items) => Node::leaf(budget, items.range(start..end).cloned().collect()),
        Items::Branch(children) => {
            let mut nodes = Vec::new();
            let mut before = 0;
            for child in children {
                if start < child.end && before < end {
                    nodes.push(cut(
                        &child.node,
                        budget,
                        start.saturating_sub(before),
                        end.min(child.end) - before,
                    )?);
                }
                before = child.end;
            }
            Node::branch(budget, nodes)
        }
    }
}

type Joined<T> = (Link<T>, Option<Link<T>>);

fn join<T: Clone>(
    left: &Link<T>,
    right: &Link<T>,
    budget: &Rc<LocalBudget>,
) -> Result<Joined<T>, HeapError> {
    match (&left.items, &right.items) {
        (Items::Leaf(a), Items::Leaf(b)) => {
            if a.len() + b.len() <= WIDTH {
                Ok((
                    Node::leaf(budget, a.iter().chain(b).cloned().collect())?,
                    None,
                ))
            } else if a.len().min(b.len()) >= WIDTH / 2 || a.len() == WIDTH || b.len() == WIDTH {
                Ok((Rc::clone(left), Some(Rc::clone(right))))
            } else {
                let mut items = a.iter().chain(b).cloned();
                let mid = (a.len() + b.len()) / 2;
                let left = Node::leaf(budget, items.by_ref().take(mid).collect())?;
                Ok((left, Some(Node::leaf(budget, items.collect())?)))
            }
        }
        (Items::Branch(a), Items::Branch(b)) if left.height == right.height => {
            let (seam, rest) = join(&a[a.len() - 1].node, &b[0].node, budget)?;
            let mut nodes: Vec<_> = a[..a.len() - 1]
                .iter()
                .map(|child| Rc::clone(&child.node))
                .collect();
            nodes.push(seam);
            nodes.extend(rest);
            nodes.extend(b[1..].iter().map(|child| Rc::clone(&child.node)));
            pack(budget, nodes)
        }
        (Items::Branch(a), _) if left.height > right.height => {
            let (seam, rest) = join(&a[a.len() - 1].node, right, budget)?;
            let mut nodes: Vec<_> = a[..a.len() - 1]
                .iter()
                .map(|child| Rc::clone(&child.node))
                .collect();
            nodes.push(seam);
            nodes.extend(rest);
            pack(budget, nodes)
        }
        (_, Items::Branch(b)) => {
            let (seam, rest) = join(left, &b[0].node, budget)?;
            let mut nodes = vec![seam];
            nodes.extend(rest);
            nodes.extend(b[1..].iter().map(|child| Rc::clone(&child.node)));
            pack(budget, nodes)
        }
        (Items::Branch(_), Items::Leaf(_)) => {
            unreachable!("branches have greater height than leaves")
        }
    }
}

fn pack<T>(budget: &Rc<LocalBudget>, mut nodes: Vec<Link<T>>) -> Result<Joined<T>, HeapError> {
    if nodes.len() <= WIDTH {
        Ok((Node::branch(budget, nodes)?, None))
    } else {
        let right = nodes.split_off(nodes.len() / 2);
        Ok((
            Node::branch(budget, nodes)?,
            Some(Node::branch(budget, right)?),
        ))
    }
}

impl<T> Index<usize> for MoList<T> {
    type Output = T;

    #[expect(
        clippy::expect_used,
        reason = "Index requires the caller to provide an in-bounds index"
    )]
    fn index(&self, index: usize) -> &T {
        self.get(index).expect("list index in bounds")
    }
}

enum Visit<'a, T> {
    Node(&'a Node<T>),
    Leaf(std::collections::vec_deque::Iter<'a, T>),
}

pub struct Iter<'a, T> {
    work: VecDeque<Visit<'a, T>>,
    remaining: usize,
}

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        while let Some(next) = self.work.pop_front() {
            match next {
                Visit::Node(node) => match &node.items {
                    Items::Leaf(items) => self.work.push_front(Visit::Leaf(items.iter())),
                    Items::Branch(children) => {
                        for child in children.iter().rev() {
                            self.work.push_front(Visit::Node(&child.node));
                        }
                    }
                },
                Visit::Leaf(mut iter) => {
                    if let Some(item) = iter.next() {
                        if iter.len() != 0 {
                            self.work.push_front(Visit::Leaf(iter));
                        }
                        self.remaining -= 1;
                        return Some(item);
                    }
                }
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<T> ExactSizeIterator for Iter<'_, T> {}

impl<'a, T> DoubleEndedIterator for Iter<'a, T> {
    fn next_back(&mut self) -> Option<&'a T> {
        while let Some(next) = self.work.pop_back() {
            match next {
                Visit::Node(node) => match &node.items {
                    Items::Leaf(items) => self.work.push_back(Visit::Leaf(items.iter())),
                    Items::Branch(children) => self
                        .work
                        .extend(children.iter().map(|child| Visit::Node(&child.node))),
                },
                Visit::Leaf(mut iter) => {
                    if let Some(item) = iter.next_back() {
                        if iter.len() != 0 {
                            self.work.push_back(Visit::Leaf(iter));
                        }
                        self.remaining -= 1;
                        return Some(item);
                    }
                }
            }
        }
        None
    }
}

impl<'a, T> IntoIterator for &'a MoList<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_matches_vec_deque_across_tree_boundaries_and_snapshots() -> Result<(), HeapError> {
        let budget = Rc::new(LocalBudget::new(crate::HeapBudget::new(64 * 1024 * 1024)));
        let mut list = MoList::default();
        let mut oracle = VecDeque::new();
        for i in 0..100_000 {
            if i % 2 == 0 {
                list.push(&budget, End::Back, i)?;
                oracle.push_back(i);
            } else {
                list.push(&budget, End::Front, i)?;
                oracle.push_front(i);
            }
        }
        assert!(list.iter().eq(&oracle));
        let snapshot = list.clone();
        let before = oracle.clone();
        let mut state = 0x1064_1827u64;
        for turn in 0..4096 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let index = (state >> 32) as usize % list.len();
            match turn % 4 {
                0 => {
                    list.set(&budget, index, -turn)?;
                    oracle[index] = -turn;
                }
                1 => {
                    list.remove(&budget, index)?;
                    oracle.remove(index);
                }
                2 => {
                    let right = list.slice(&budget, index, list.len() - index)?;
                    let left = list.slice(&budget, 0, index)?;
                    list = right.concat(&budget, &left)?;
                    oracle.rotate_left(index);
                }
                _ => {
                    list.push(&budget, End::Front, -turn)?;
                    oracle.push_front(-turn);
                }
            }
            assert_eq!(list.len(), oracle.len());
            assert_eq!(list.get(index), oracle.get(index));
            if turn % 128 == 0 {
                assert!(list.iter().eq(&oracle));
                assert!(list.iter().rev().eq(oracle.iter().rev()));
            }
        }
        assert!(snapshot.iter().eq(&before));
        assert!(list.iter().eq(&oracle));
        drop(snapshot);
        drop(list);
        assert_eq!(budget.shared.used(), 0);
        Ok(())
    }
}
