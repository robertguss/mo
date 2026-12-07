use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Index;
use std::rc::Rc;

use crate::{HeapError, LocalBudget, OBJECT_OVERHEAD};

const WIDTH: usize = 32;
const BITS: usize = 5;
const MAX_DENSE_HEIGHT: u8 = 11;
const _: () = assert!(usize::BITS >= 64);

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

    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes.get()
    }

    #[inline]
    pub(crate) fn grow(&self, extra: usize) -> Result<(), HeapError> {
        if extra != 0 {
            self.budget.charge(extra)?;
            self.bytes.set(self.bytes.get() + extra);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn shrink(&self, released: usize) {
        if released != 0 {
            self.bytes.set(self.bytes.get() - released);
            self.budget.release(released);
        }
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
    Leaf(Vec<T>),
    Branch(Vec<Child<T>>),
}

struct Node<T> {
    charge: Charge,
    height: u8,
    dense: bool,
    items: Items<T>,
}

#[inline]
fn full_child_size(parent_height: u8) -> usize {
    1usize << (BITS * usize::from(parent_height))
}

fn branch_is_dense<T>(height: u8, children: &[Child<T>]) -> bool {
    if height == 0 || height > MAX_DENSE_HEIGHT {
        return false;
    }
    let full = full_child_size(height);
    let prefix = children.len().saturating_sub(1);
    children[..prefix]
        .iter()
        .all(|child| child.node.dense && child.node.len() == full)
        && children.last().is_none_or(|child| child.node.dense)
}

impl<T> Node<T> {
    #[inline]
    fn len(&self) -> usize {
        match &self.items {
            Items::Leaf(items) => items.len(),
            Items::Branch(children) => children.last().map_or(0, |last| last.end),
        }
    }

    #[inline]
    fn slot_count(&self) -> usize {
        match &self.items {
            Items::Leaf(items) => items.len(),
            Items::Branch(children) => children.len(),
        }
    }

    fn leaf(budget: &Rc<LocalBudget>, items: Vec<T>) -> Result<Link<T>, HeapError> {
        let bytes = OBJECT_OVERHEAD + items.len() * size_of::<T>();
        let charge = Charge::new(budget, bytes)?;
        Ok(Rc::new(Self {
            charge,
            height: 0,
            dense: true,
            items: Items::Leaf(items),
        }))
    }

    fn leaf_with_one(budget: &Rc<LocalBudget>, item: T) -> Result<Link<T>, HeapError> {
        let mut items = Vec::with_capacity(WIDTH);
        items.push(item);
        Self::leaf(budget, items)
    }

    fn branch(budget: &Rc<LocalBudget>, nodes: Vec<Link<T>>) -> Result<Link<T>, HeapError> {
        let bytes = OBJECT_OVERHEAD + nodes.len() * size_of::<Child<T>>();
        let charge = Charge::new(budget, bytes)?;
        let height = nodes.first().map_or(1, |child| child.height + 1);
        let mut end = 0;
        let mut children = Vec::with_capacity(nodes.len().max(WIDTH.min(4)));
        for node in nodes {
            end += node.len();
            children.push(Child { node, end });
        }
        let dense = branch_is_dense(height, &children);
        Ok(Rc::new(Self {
            charge,
            height,
            dense,
            items: Items::Branch(children),
        }))
    }
}

impl<T: Clone> Node<T> {
    fn clone_with_charge(&self, charge: Charge) -> Self {
        Self {
            charge,
            height: self.height,
            dense: self.dense,
            items: self.items.clone(),
        }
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
    #[inline]
    pub fn len(&self) -> usize {
        self.root.as_ref().map_or(0, |node| node.len())
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub fn front(&self) -> Option<&T> {
        self.get(0)
    }

    pub fn back(&self) -> Option<&T> {
        self.len().checked_sub(1).and_then(|last| self.get(last))
    }

    #[inline]
    pub fn get(&self, mut index: usize) -> Option<&T> {
        let mut node = self.root.as_deref()?;
        loop {
            match &node.items {
                Items::Leaf(items) => return items.get(index),
                Items::Branch(children) => {
                    let child = if node.dense {
                        let shift = BITS * usize::from(node.height);
                        let idx = index >> shift;
                        index &= (1usize << shift) - 1;
                        idx
                    } else {
                        let idx = children.partition_point(|child| child.end <= index);
                        index -= idx.checked_sub(1).map_or(0, |prev| children[prev].end);
                        idx
                    };
                    node = &children.get(child)?.node;
                }
            }
        }
    }

    #[inline]
    pub(crate) fn get_mut_unique(&mut self, mut index: usize) -> Option<&mut T> {
        let mut link = self.root.as_mut()?;
        loop {
            let node = Rc::get_mut(link)?;
            let dense = node.dense;
            let height = node.height;
            match &mut node.items {
                Items::Leaf(items) => return items.get_mut(index),
                Items::Branch(children) => {
                    let child = if dense {
                        let shift = BITS * usize::from(height);
                        let idx = index >> shift;
                        index &= (1usize << shift) - 1;
                        idx
                    } else {
                        let idx = children.partition_point(|child| child.end <= index);
                        index -= idx.checked_sub(1).map_or(0, |prev| children[prev].end);
                        idx
                    };
                    link = &mut children.get_mut(child)?.node;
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
        let Some(root) = self.root.as_deref() else {
            return Iter {
                front: None,
                back: None,
                work: VecDeque::new(),
                remaining: 0,
            };
        };
        let remaining = root.len();
        match &root.items {
            Items::Leaf(items) => Iter {
                front: Some(items.iter()),
                back: None,
                work: VecDeque::new(),
                remaining,
            },
            Items::Branch(_) => {
                let mut work = VecDeque::with_capacity(8);
                work.push_back(root);
                Iter {
                    front: None,
                    back: None,
                    work,
                    remaining,
                }
            }
        }
    }

    pub(crate) fn from_items(
        budget: &Rc<LocalBudget>,
        items: impl IntoIterator<Item = T>,
    ) -> Result<Self, HeapError> {
        let mut items = items.into_iter();
        let first_chunk: Vec<T> = items.by_ref().take(WIDTH).collect();
        if first_chunk.is_empty() {
            return Ok(Self { root: None });
        }
        let first_leaf = Node::leaf(budget, first_chunk)?;
        let Some(next_item) = items.next() else {
            return Ok(Self {
                root: Some(first_leaf),
            });
        };
        let mut nodes = vec![first_leaf];
        let mut chunk = Vec::with_capacity(WIDTH);
        chunk.push(next_item);
        for item in items {
            if chunk.len() == WIDTH {
                nodes.push(Node::leaf(budget, chunk)?);
                chunk = Vec::with_capacity(WIDTH);
            }
            chunk.push(item);
        }
        if !chunk.is_empty() {
            nodes.push(Node::leaf(budget, chunk)?);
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
    #[inline]
    pub(crate) fn push(
        &mut self,
        budget: &Rc<LocalBudget>,
        end: End,
        item: T,
    ) -> Result<(), HeapError> {
        match end {
            End::Back => self.push_back(budget, item),
            End::Front => self.push_front(budget, item),
        }
    }

    #[inline]
    fn push_back(&mut self, budget: &Rc<LocalBudget>, item: T) -> Result<(), HeapError> {
        let Some(root) = &mut self.root else {
            self.root = Some(Node::leaf_with_one(budget, item)?);
            return Ok(());
        };
        if let Some(root_node) = Rc::get_mut(root) {
            match &mut root_node.items {
                Items::Leaf(items) if items.len() < WIDTH => {
                    root_node.charge.grow(size_of::<T>())?;
                    items.push(item);
                    return Ok(());
                }
                Items::Branch(c0) => {
                    let i0 = c0.len() - 1;
                    if let Some(n1) = Rc::get_mut(&mut c0[i0].node) {
                        match &mut n1.items {
                            Items::Leaf(items) if items.len() < WIDTH => {
                                n1.charge.grow(size_of::<T>())?;
                                items.push(item);
                                c0[i0].end += 1;
                                return Ok(());
                            }
                            Items::Branch(c1) => {
                                let i1 = c1.len() - 1;
                                if let Some(n2) = Rc::get_mut(&mut c1[i1].node) {
                                    match &mut n2.items {
                                        Items::Leaf(items) if items.len() < WIDTH => {
                                            n2.charge.grow(size_of::<T>())?;
                                            items.push(item);
                                            c1[i1].end += 1;
                                            c0[i0].end += 1;
                                            return Ok(());
                                        }
                                        Items::Branch(c2) => {
                                            let i2 = c2.len() - 1;
                                            if let Some(n3) = Rc::get_mut(&mut c2[i2].node)
                                                && let Items::Leaf(items) = &mut n3.items
                                                && items.len() < WIDTH
                                            {
                                                n3.charge.grow(size_of::<T>())?;
                                                items.push(item);
                                                c2[i2].end += 1;
                                                c1[i1].end += 1;
                                                c0[i0].end += 1;
                                                return Ok(());
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(sibling) = push_back_node(root, budget, item)? {
            let new_root = Node::branch(budget, vec![Rc::clone(root), sibling])?;
            *root = compact_if_sparse(new_root, budget)?;
        }
        Ok(())
    }

    fn push_front(&mut self, budget: &Rc<LocalBudget>, item: T) -> Result<(), HeapError> {
        let Some(root) = &mut self.root else {
            self.root = Some(Node::leaf_with_one(budget, item)?);
            return Ok(());
        };
        if let Some(sibling) = push_front_node(root, budget, item)? {
            let new_root = Node::branch(budget, vec![sibling, Rc::clone(root)])?;
            *root = compact_if_sparse(new_root, budget)?;
        }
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
        if root.height > 0 && root.len() <= WIDTH {
            root = compact_node(&root, budget)?;
        }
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
        let mut root = match right {
            Some(right) => Node::branch(budget, vec![left, right])?,
            None => left,
        };
        collapse_root(&mut root);
        let root = compact_if_sparse(root, budget)?;
        Ok(Self { root: Some(root) })
    }
}

fn push_back_node<T: Clone>(
    link: &mut Link<T>,
    budget: &Rc<LocalBudget>,
    item: T,
) -> Result<Option<Link<T>>, HeapError> {
    if let Some(node) = Rc::get_mut(link) {
        let height = node.height;
        match &mut node.items {
            Items::Leaf(items) => {
                if items.len() < WIDTH {
                    node.charge.grow(size_of::<T>())?;
                    items.push(item);
                    Ok(None)
                } else {
                    Ok(Some(Node::leaf_with_one(budget, item)?))
                }
            }
            Items::Branch(children) => {
                let last = children.len() - 1;
                if let Some(split_child) = push_back_node(&mut children[last].node, budget, item)? {
                    if children.len() < WIDTH {
                        node.charge.grow(size_of::<Child<T>>())?;
                        if node.dense {
                            let full = full_child_size(height);
                            let prev = &children[last].node;
                            node.dense = prev.dense && prev.len() == full && split_child.dense;
                        }
                        let end = children[last].end + split_child.len();
                        children.push(Child {
                            node: split_child,
                            end,
                        });
                        Ok(None)
                    } else {
                        Ok(Some(Node::branch(budget, vec![split_child])?))
                    }
                } else {
                    children[last].end += 1;
                    if node.dense && !children[last].node.dense {
                        node.dense = false;
                    }
                    Ok(None)
                }
            }
        }
    } else {
        match &link.items {
            Items::Leaf(items) => {
                if items.len() < WIDTH {
                    let charge = Charge::new(budget, link.charge.bytes() + size_of::<T>())?;
                    let mut cloned = link.clone_with_charge(charge);
                    let Items::Leaf(cloned_items) = &mut cloned.items else {
                        unreachable!("leaf cloned as leaf")
                    };
                    cloned_items.push(item);
                    *link = Rc::new(cloned);
                    Ok(None)
                } else {
                    Ok(Some(Node::leaf_with_one(budget, item)?))
                }
            }
            Items::Branch(children) => {
                let last = children.len() - 1;
                let mut child_link = Rc::clone(&children[last].node);
                if let Some(split_child) = push_back_node(&mut child_link, budget, item)? {
                    if children.len() < WIDTH {
                        let charge =
                            Charge::new(budget, link.charge.bytes() + size_of::<Child<T>>())?;
                        let mut cloned = link.clone_with_charge(charge);
                        let height = cloned.height;
                        let Items::Branch(cloned_children) = &mut cloned.items else {
                            unreachable!("branch cloned as branch")
                        };
                        cloned_children[last].node = child_link;
                        if cloned.dense {
                            let full = full_child_size(height);
                            let prev = &cloned_children[last].node;
                            cloned.dense = prev.dense && prev.len() == full && split_child.dense;
                        }
                        let end = cloned_children[last].end + split_child.len();
                        cloned_children.push(Child {
                            node: split_child,
                            end,
                        });
                        *link = Rc::new(cloned);
                        Ok(None)
                    } else {
                        Ok(Some(Node::branch(budget, vec![split_child])?))
                    }
                } else {
                    let charge = Charge::new(budget, link.charge.bytes())?;
                    let mut cloned = link.clone_with_charge(charge);
                    let Items::Branch(cloned_children) = &mut cloned.items else {
                        unreachable!("branch cloned as branch")
                    };
                    cloned_children[last].node = child_link;
                    cloned_children[last].end += 1;
                    if cloned.dense && !cloned_children[last].node.dense {
                        cloned.dense = false;
                    }
                    *link = Rc::new(cloned);
                    Ok(None)
                }
            }
        }
    }
}

fn push_front_node<T: Clone>(
    link: &mut Link<T>,
    budget: &Rc<LocalBudget>,
    item: T,
) -> Result<Option<Link<T>>, HeapError> {
    if let Some(node) = Rc::get_mut(link) {
        match &mut node.items {
            Items::Leaf(items) => {
                if items.len() < WIDTH {
                    node.charge.grow(size_of::<T>())?;
                    items.insert(0, item);
                    Ok(None)
                } else {
                    Ok(Some(Node::leaf_with_one(budget, item)?))
                }
            }
            Items::Branch(children) => {
                if let Some(split_child) = push_front_node(&mut children[0].node, budget, item)? {
                    if children.len() < WIDTH {
                        node.charge.grow(size_of::<Child<T>>())?;
                        let added = split_child.len();
                        for child in children.iter_mut() {
                            child.end += added;
                        }
                        children.insert(
                            0,
                            Child {
                                node: split_child,
                                end: added,
                            },
                        );
                        node.dense = false;
                        Ok(None)
                    } else {
                        Ok(Some(Node::branch(budget, vec![split_child])?))
                    }
                } else {
                    for child in children.iter_mut() {
                        child.end += 1;
                    }
                    node.dense = false;
                    Ok(None)
                }
            }
        }
    } else {
        match &link.items {
            Items::Leaf(items) => {
                if items.len() < WIDTH {
                    let charge = Charge::new(budget, link.charge.bytes() + size_of::<T>())?;
                    let mut cloned = link.clone_with_charge(charge);
                    let Items::Leaf(cloned_items) = &mut cloned.items else {
                        unreachable!("leaf cloned as leaf")
                    };
                    cloned_items.insert(0, item);
                    *link = Rc::new(cloned);
                    Ok(None)
                } else {
                    Ok(Some(Node::leaf_with_one(budget, item)?))
                }
            }
            Items::Branch(children) => {
                let mut child_link = Rc::clone(&children[0].node);
                if let Some(split_child) = push_front_node(&mut child_link, budget, item)? {
                    if children.len() < WIDTH {
                        let charge =
                            Charge::new(budget, link.charge.bytes() + size_of::<Child<T>>())?;
                        let mut cloned = link.clone_with_charge(charge);
                        let Items::Branch(cloned_children) = &mut cloned.items else {
                            unreachable!("branch cloned as branch")
                        };
                        cloned_children[0].node = child_link;
                        let added = split_child.len();
                        for child in cloned_children.iter_mut() {
                            child.end += added;
                        }
                        cloned_children.insert(
                            0,
                            Child {
                                node: split_child,
                                end: added,
                            },
                        );
                        cloned.dense = false;
                        *link = Rc::new(cloned);
                        Ok(None)
                    } else {
                        Ok(Some(Node::branch(budget, vec![split_child])?))
                    }
                } else {
                    let charge = Charge::new(budget, link.charge.bytes())?;
                    let mut cloned = link.clone_with_charge(charge);
                    let Items::Branch(cloned_children) = &mut cloned.items else {
                        unreachable!("branch cloned as branch")
                    };
                    cloned_children[0].node = child_link;
                    for child in cloned_children.iter_mut() {
                        child.end += 1;
                    }
                    cloned.dense = false;
                    *link = Rc::new(cloned);
                    Ok(None)
                }
            }
        }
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
            let (first, mut before) = if node.dense {
                let shift = BITS * usize::from(node.height);
                let idx = start >> shift;
                (idx, idx << shift)
            } else {
                let idx = children.partition_point(|child| child.end <= start);
                let before = idx.checked_sub(1).map_or(0, |prev| children[prev].end);
                (idx, before)
            };
            if first >= children.len() {
                return None;
            }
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
        Items::Leaf(items) => items.reverse(),
        Items::Branch(children) => {
            children.reverse();
            let mut end = 0;
            for child in children.iter_mut() {
                reverse_in_place(&mut child.node);
                end += child.node.len();
                child.end = end;
            }
            node.dense = branch_is_dense(node.height, children);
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
            node.dense = false;
            (old_len - children.len()) * size_of::<Child<T>>()
        }
    };
    node.charge.shrink(released);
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
        node.charge.grow(extra)?;
        if let Err(err) = edit(node) {
            node.charge.shrink(extra);
            return Err(err);
        }
        return Ok(());
    }
    let charge = Charge::new(budget, link.charge.bytes() + extra)?;
    let mut cloned = link.clone_with_charge(charge);
    edit(&mut cloned)?;
    *link = Rc::new(cloned);
    Ok(())
}

fn set_at<T: Clone>(
    link: &mut Link<T>,
    budget: &Rc<LocalBudget>,
    index: usize,
    item: T,
) -> Result<(), HeapError> {
    edit_node(link, budget, 0, |node| {
        let dense = node.dense;
        let height = node.height;
        match &mut node.items {
            Items::Leaf(items) => items[index] = item,
            Items::Branch(children) => {
                let (child, sub_index) = if dense {
                    let shift = BITS * usize::from(height);
                    (index >> shift, index & ((1usize << shift) - 1))
                } else {
                    let idx = children.partition_point(|child| child.end <= index);
                    let before = idx.checked_sub(1).map_or(0, |prev| children[prev].end);
                    (idx, index - before)
                };
                set_at(&mut children[child].node, budget, sub_index, item)?;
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
        let dense = node.dense;
        let height = node.height;
        let released = match &mut node.items {
            Items::Leaf(items) => {
                items.remove(index);
                size_of::<T>()
            }
            Items::Branch(children) => {
                let (child, sub_index) = if dense {
                    let shift = BITS * usize::from(height);
                    (index >> shift, index & ((1usize << shift) - 1))
                } else {
                    let idx = children.partition_point(|child| child.end <= index);
                    let before = idx.checked_sub(1).map_or(0, |prev| children[prev].end);
                    (idx, index - before)
                };
                let released = if children[child].node.len() == 1 {
                    children.remove(child);
                    size_of::<Child<T>>()
                } else {
                    remove_at(&mut children[child].node, budget, sub_index)?;
                    0
                };
                for entry in &mut children[child..] {
                    entry.end -= 1;
                }
                node.dense = false;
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
        Items::Leaf(items) => Node::leaf(budget, items[start..end].to_vec()),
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

fn rebalance_nodes<T: Clone>(
    budget: &Rc<LocalBudget>,
    nodes: Vec<Link<T>>,
) -> Result<Vec<Link<T>>, HeapError> {
    if nodes.len() <= 1 {
        return Ok(nodes);
    }
    let has_mergeable_pair = nodes
        .windows(2)
        .any(|w| w[0].slot_count() + w[1].slot_count() <= WIDTH);
    if !has_mergeable_pair {
        return Ok(nodes);
    }
    let is_leaf = matches!(nodes[0].items, Items::Leaf(_));
    let mut out = Vec::with_capacity(nodes.len());
    if is_leaf {
        let mut pending: Vec<T> = Vec::new();
        for node in nodes {
            let Items::Leaf(items) = &node.items else {
                unreachable!("siblings share height")
            };
            if pending.is_empty() && items.len() == WIDTH {
                out.push(node);
                continue;
            }
            if !pending.is_empty() && pending.len() + items.len() > WIDTH {
                out.push(Node::leaf(budget, std::mem::take(&mut pending))?);
            }
            if pending.is_empty() && items.len() == WIDTH {
                out.push(node);
            } else {
                pending.extend(items.iter().cloned());
                if pending.len() == WIDTH {
                    out.push(Node::leaf(budget, std::mem::take(&mut pending))?);
                }
            }
        }
        if !pending.is_empty() {
            out.push(Node::leaf(budget, pending)?);
        }
    } else {
        let mut pending: Vec<Link<T>> = Vec::new();
        for node in nodes {
            let Items::Branch(children) = &node.items else {
                unreachable!("siblings share height")
            };
            if pending.is_empty() && children.len() == WIDTH {
                out.push(node);
                continue;
            }
            if !pending.is_empty() && pending.len() + children.len() > WIDTH {
                out.push(Node::branch(budget, std::mem::take(&mut pending))?);
            }
            if pending.is_empty() && children.len() == WIDTH {
                out.push(node);
            } else {
                pending.extend(children.iter().map(|c| Rc::clone(&c.node)));
                if pending.len() == WIDTH {
                    out.push(Node::branch(budget, std::mem::take(&mut pending))?);
                }
            }
        }
        if !pending.is_empty() {
            out.push(Node::branch(budget, pending)?);
        }
    }
    Ok(out)
}

fn collect_node_items<T: Clone>(node: &Link<T>, out: &mut Vec<T>) {
    let mut stack = vec![Rc::clone(node)];
    while let Some(cur) = stack.pop() {
        match &cur.items {
            Items::Leaf(items) => out.extend(items.iter().cloned()),
            Items::Branch(children) => {
                for child in children.iter().rev() {
                    stack.push(Rc::clone(&child.node));
                }
            }
        }
    }
}

fn compact_node<T: Clone>(node: &Link<T>, budget: &Rc<LocalBudget>) -> Result<Link<T>, HeapError> {
    let mut items = Vec::with_capacity(node.len());
    collect_node_items(node, &mut items);
    let list = MoList::from_items(budget, items)?;
    Ok(list.root.unwrap_or_else(|| Rc::clone(node)))
}

fn compact_if_sparse<T: Clone>(
    root: Link<T>,
    budget: &Rc<LocalBudget>,
) -> Result<Link<T>, HeapError> {
    if root.height == 0 {
        return Ok(root);
    }
    let min_dense_like = 1usize << (4 * usize::from(root.height).min(15));
    if root.height >= MAX_DENSE_HEIGHT || root.len() <= min_dense_like {
        return compact_node(&root, budget);
    }
    Ok(root)
}

fn pack<T: Clone>(
    budget: &Rc<LocalBudget>,
    nodes: Vec<Link<T>>,
) -> Result<Joined<T>, HeapError> {
    let mut nodes = rebalance_nodes(budget, nodes)?;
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

pub struct Iter<'a, T> {
    front: Option<std::slice::Iter<'a, T>>,
    back: Option<std::slice::Iter<'a, T>>,
    work: VecDeque<&'a Node<T>>,
    remaining: usize,
}

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<&'a T> {
        if let Some(iter) = &mut self.front {
            if let Some(item) = iter.next() {
                self.remaining -= 1;
                return Some(item);
            }
            self.front = None;
        }
        while let Some(node) = self.work.pop_front() {
            match &node.items {
                Items::Leaf(items) => {
                    let mut iter = items.iter();
                    if let Some(item) = iter.next() {
                        if iter.len() != 0 {
                            self.front = Some(iter);
                        }
                        self.remaining -= 1;
                        return Some(item);
                    }
                }
                Items::Branch(children) => {
                    for child in children.iter().rev() {
                        self.work.push_front(&child.node);
                    }
                }
            }
        }
        if let Some(iter) = &mut self.back {
            if let Some(item) = iter.next() {
                self.remaining -= 1;
                return Some(item);
            }
            self.back = None;
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<T> ExactSizeIterator for Iter<'_, T> {}

impl<'a, T> DoubleEndedIterator for Iter<'a, T> {
    #[inline]
    fn next_back(&mut self) -> Option<&'a T> {
        if let Some(iter) = &mut self.back {
            if let Some(item) = iter.next_back() {
                self.remaining -= 1;
                return Some(item);
            }
            self.back = None;
        }
        while let Some(node) = self.work.pop_back() {
            match &node.items {
                Items::Leaf(items) => {
                    let mut iter = items.iter();
                    if let Some(item) = iter.next_back() {
                        if iter.len() != 0 {
                            self.back = Some(iter);
                        }
                        self.remaining -= 1;
                        return Some(item);
                    }
                }
                Items::Branch(children) => {
                    self.work.extend(children.iter().map(|child| &*child.node));
                }
            }
        }
        if let Some(iter) = &mut self.front {
            if let Some(item) = iter.next_back() {
                self.remaining -= 1;
                return Some(item);
            }
            self.front = None;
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

    #[test]
    fn repeated_slice_and_concat_bounds_tree_height_and_preserves_values() -> Result<(), HeapError>
    {
        let budget = Rc::new(LocalBudget::new(crate::HeapBudget::new(64 * 1024 * 1024)));
        let xs = MoList::from_items(&budget, 0..33usize)?;
        let mut b = xs.slice(&budget, 31, 2)?;
        for _ in 0..300 {
            let mut acc = b.clone();
            for _ in 0..31 {
                acc = acc.concat(&budget, &b)?;
            }
            assert_eq!(acc.len(), 64);
            assert!(acc.root.as_ref().is_none_or(|r| r.height <= 4));
            b = acc.slice(&budget, 30, 2)?;
            assert_eq!(b.len(), 2);
            assert_eq!(b.get(0), Some(&31));
            assert_eq!(b.get(1), Some(&32));
            assert!(b.root.as_ref().is_none_or(|r| r.height <= 4));
        }
        drop(b);
        drop(xs);
        assert_eq!(budget.shared.used(), 0);
        Ok(())
    }
}
