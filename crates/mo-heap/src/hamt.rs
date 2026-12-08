use std::rc::Rc;

use crate::rrb::Charge;
use crate::{HeapError, LocalBudget, OBJECT_OVERHEAD};

type Link = Rc<Node>;

#[derive(Clone, Default)]
pub(crate) struct Hamt(Option<Link>);

struct Node {
    charge: Charge,
    data: Data,
}

#[derive(Clone)]
enum Data {
    Leaf { hash: u64, slot: usize },
    Bucket { hash: u64, slots: Vec<usize> },
    Branch { bitmap: u32, children: Vec<Link> },
}

impl Node {
    fn new(budget: &Rc<LocalBudget>, data: Data) -> Result<Link, HeapError> {
        let payload = match &data {
            Data::Leaf { .. } => size_of::<usize>(),
            Data::Bucket { slots, .. } => slots.len() * size_of::<usize>(),
            Data::Branch { children, .. } => children.len() * size_of::<Link>(),
        };
        let charge = Charge::new(budget, OBJECT_OVERHEAD + payload)?;
        Ok(Rc::new(Self { charge, data }))
    }

    fn clone_with_charge(&self, charge: Charge) -> Self {
        Self {
            charge,
            data: self.data.clone(),
        }
    }
}

pub(crate) enum HamtHit<'a> {
    Empty,
    One(usize),
    Many(&'a [usize]),
}

impl Hamt {
    #[inline]
    pub(crate) fn get_hit(&self, hash: u64) -> HamtHit<'_> {
        let mut current = self.0.as_deref();
        let mut depth = 0;
        while let Some(node) = current {
            match &node.data {
                Data::Leaf { hash: stored, slot } => {
                    return if hash == *stored {
                        HamtHit::One(*slot)
                    } else {
                        HamtHit::Empty
                    };
                }
                Data::Bucket {
                    hash: stored,
                    slots,
                } => {
                    return if hash == *stored {
                        HamtHit::Many(slots)
                    } else {
                        HamtHit::Empty
                    };
                }
                Data::Branch { bitmap, children } => {
                    let bit = bit_at(hash, depth);
                    if bit & bitmap == 0 {
                        return HamtHit::Empty;
                    }
                    current = Some(&children[index(*bitmap, bit)]);
                    depth += 1;
                }
            }
        }
        HamtHit::Empty
    }

    #[cfg(test)]
    pub(crate) fn get(&self, hash: u64) -> &[usize] {
        match self.get_hit(hash) {
            HamtHit::Empty => &[],
            HamtHit::One(slot) => {
                let mut current = self.0.as_deref();
                let mut depth = 0;
                while let Some(node) = current {
                    match &node.data {
                        Data::Leaf { slot: s, .. } => {
                            debug_assert_eq!(*s, slot);
                            return std::slice::from_ref(s);
                        }
                        Data::Bucket { slots, .. } => return slots,
                        Data::Branch { bitmap, children } => {
                            let bit = bit_at(hash, depth);
                            current = Some(&children[index(*bitmap, bit)]);
                            depth += 1;
                        }
                    }
                }
                &[]
            }
            HamtHit::Many(slots) => slots,
        }
    }

    pub(crate) fn insert(
        &mut self,
        budget: &Rc<LocalBudget>,
        hash: u64,
        slot: usize,
        commit: impl FnOnce() -> Result<(), HeapError>,
    ) -> Result<(), HeapError> {
        match &mut self.0 {
            Some(root) => insert_at(root, budget, hash, slot, 0, commit),
            None => {
                let node = leaf(budget, hash, slot)?;
                commit()?;
                self.0 = Some(node);
                Ok(())
            }
        }
    }

    pub(crate) fn insert_if_absent<S>(
        &mut self,
        budget: &Rc<LocalBudget>,
        hash: u64,
        slot: usize,
        state: &mut S,
        matches_slot: impl Fn(&S, usize) -> bool,
        commit: impl FnOnce(&mut S) -> Result<(), HeapError>,
    ) -> Result<bool, HeapError> {
        match &mut self.0 {
            Some(root) => {
                insert_if_absent_at(root, budget, hash, slot, 0, state, &matches_slot, commit)
            }
            None => {
                let node = leaf(budget, hash, slot)?;
                commit(state)?;
                self.0 = Some(node);
                Ok(true)
            }
        }
    }

    pub(crate) fn remove(
        &mut self,
        budget: &Rc<LocalBudget>,
        hash: u64,
        slot: usize,
        commit: impl FnOnce() -> Result<(), HeapError>,
    ) -> Result<(), HeapError> {
        if let Some(root) = &mut self.0
            && remove_at(root, budget, hash, slot, 0, commit)?
        {
            self.0 = None;
        }
        Ok(())
    }
}

#[inline]
fn bit_at(hash: u64, depth: u32) -> u32 {
    1 << ((hash >> (depth * 5)) & 31)
}

#[inline]
fn index(bitmap: u32, bit: u32) -> usize {
    (bitmap & (bit - 1)).count_ones() as usize
}

fn leaf(budget: &Rc<LocalBudget>, hash: u64, slot: usize) -> Result<Link, HeapError> {
    Node::new(budget, Data::Leaf { hash, slot })
}

fn fork(
    previous: &Link,
    previous_hash: u64,
    new: Link,
    hash: u64,
    depth: u32,
    budget: &Rc<LocalBudget>,
) -> Result<Link, HeapError> {
    let left = bit_at(previous_hash, depth);
    let right = bit_at(hash, depth);
    let children = if left == right {
        vec![fork(previous, previous_hash, new, hash, depth + 1, budget)?]
    } else if left < right {
        vec![Rc::clone(previous), new]
    } else {
        vec![new, Rc::clone(previous)]
    };
    Node::new(
        budget,
        Data::Branch {
            bitmap: left | right,
            children,
        },
    )
}

fn edit_node<R>(
    link: &mut Link,
    budget: &Rc<LocalBudget>,
    extra: usize,
    edit: impl FnOnce(&mut Node) -> Result<R, HeapError>,
) -> Result<R, HeapError> {
    if let Some(node) = Rc::get_mut(link) {
        if extra == 0 {
            return edit(node);
        }
        node.charge.grow(extra)?;
        match edit(node) {
            Ok(result) => Ok(result),
            Err(err) => {
                node.charge.shrink(extra);
                Err(err)
            }
        }
    } else {
        let charge = Charge::new(budget, link.charge.bytes() + extra)?;
        let mut cloned = link.clone_with_charge(charge);
        let result = edit(&mut cloned)?;
        *link = Rc::new(cloned);
        Ok(result)
    }
}

fn insert_at(
    link: &mut Link,
    budget: &Rc<LocalBudget>,
    hash: u64,
    slot: usize,
    depth: u32,
    commit: impl FnOnce() -> Result<(), HeapError>,
) -> Result<(), HeapError> {
    match &link.data {
        Data::Leaf { hash: stored, .. } | Data::Bucket { hash: stored, .. } if *stored != hash => {
            let new = leaf(budget, hash, slot)?;
            let branched = fork(link, *stored, new, hash, depth, budget)?;
            commit()?;
            *link = branched;
            Ok(())
        }
        Data::Leaf { .. } => edit_node(link, budget, size_of::<usize>(), |node| {
            commit()?;
            let Data::Leaf {
                hash: stored_hash,
                slot: first_slot,
            } = node.data
            else {
                unreachable!("leaf checked before edit")
            };
            node.data = Data::Bucket {
                hash: stored_hash,
                slots: vec![first_slot, slot],
            };
            Ok(())
        }),
        Data::Bucket { .. } => edit_node(link, budget, size_of::<usize>(), |node| {
            commit()?;
            let Data::Bucket { slots, .. } = &mut node.data else {
                unreachable!("bucket checked before edit")
            };
            slots.push(slot);
            Ok(())
        }),
        Data::Branch { bitmap, .. } => {
            let bit = bit_at(hash, depth);
            let at = index(*bitmap, bit);
            let extra = if *bitmap & bit == 0 {
                size_of::<Link>()
            } else {
                0
            };
            edit_node(link, budget, extra, |node| {
                let Data::Branch { bitmap, children } = &mut node.data else {
                    unreachable!("branch checked before edit")
                };
                if *bitmap & bit == 0 {
                    let child = leaf(budget, hash, slot)?;
                    commit()?;
                    children.insert(at, child);
                    *bitmap |= bit;
                    Ok(())
                } else {
                    insert_at(&mut children[at], budget, hash, slot, depth + 1, commit)
                }
            })
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive HAMT single-pass insert threads node, budget, hash, slot, depth, state, and callbacks"
)]
fn insert_if_absent_at<S>(
    link: &mut Link,
    budget: &Rc<LocalBudget>,
    hash: u64,
    slot: usize,
    depth: u32,
    state: &mut S,
    matches_slot: &impl Fn(&S, usize) -> bool,
    commit: impl FnOnce(&mut S) -> Result<(), HeapError>,
) -> Result<bool, HeapError> {
    match &link.data {
        Data::Leaf {
            hash: stored,
            slot: existing,
        } if *stored == hash => {
            if matches_slot(state, *existing) {
                return Ok(false);
            }
            edit_node(link, budget, size_of::<usize>(), |node| {
                commit(state)?;
                let Data::Leaf {
                    hash: stored_hash,
                    slot: first_slot,
                } = node.data
                else {
                    unreachable!("leaf checked before edit")
                };
                node.data = Data::Bucket {
                    hash: stored_hash,
                    slots: vec![first_slot, slot],
                };
                Ok(true)
            })
        }
        Data::Bucket {
            hash: stored,
            slots,
        } if *stored == hash => {
            if slots.iter().any(|&existing| matches_slot(state, existing)) {
                return Ok(false);
            }
            edit_node(link, budget, size_of::<usize>(), |node| {
                commit(state)?;
                let Data::Bucket { slots, .. } = &mut node.data else {
                    unreachable!("bucket checked before edit")
                };
                slots.push(slot);
                Ok(true)
            })
        }
        Data::Leaf { hash: stored, .. } | Data::Bucket { hash: stored, .. } => {
            let new = leaf(budget, hash, slot)?;
            let branched = fork(link, *stored, new, hash, depth, budget)?;
            commit(state)?;
            *link = branched;
            Ok(true)
        }
        Data::Branch { bitmap, children } => {
            let bit = bit_at(hash, depth);
            let at = index(*bitmap, bit);
            if *bitmap & bit == 0 {
                edit_node(link, budget, size_of::<Link>(), |node| {
                    let Data::Branch { bitmap, children } = &mut node.data else {
                        unreachable!("branch checked before edit")
                    };
                    let child = leaf(budget, hash, slot)?;
                    commit(state)?;
                    children.insert(at, child);
                    *bitmap |= bit;
                    Ok(true)
                })
            } else {
                if Rc::strong_count(link) > 1
                    && contains_at(&children[at], hash, depth + 1, state, matches_slot)
                {
                    return Ok(false);
                }
                edit_node(link, budget, 0, |node| {
                    let Data::Branch { children, .. } = &mut node.data else {
                        unreachable!("branch checked before edit")
                    };
                    insert_if_absent_at(
                        &mut children[at],
                        budget,
                        hash,
                        slot,
                        depth + 1,
                        state,
                        matches_slot,
                        commit,
                    )
                })
            }
        }
    }
}

fn contains_at<S>(
    link: &Link,
    hash: u64,
    depth: u32,
    state: &S,
    matches_slot: &impl Fn(&S, usize) -> bool,
) -> bool {
    let mut node = link;
    let mut level = depth;
    loop {
        match &node.data {
            Data::Leaf {
                hash: stored,
                slot: existing,
            } => return *stored == hash && matches_slot(state, *existing),
            Data::Bucket {
                hash: stored,
                slots,
            } => {
                return *stored == hash
                    && slots.iter().any(|&existing| matches_slot(state, existing));
            }
            Data::Branch { bitmap, children } => {
                let bit = bit_at(hash, level);
                if *bitmap & bit == 0 {
                    return false;
                }
                node = &children[index(*bitmap, bit)];
                level += 1;
            }
        }
    }
}

enum RemoveResult {
    Kept,
    Empty,
    Collapse(Link),
}

fn is_collapsible_leaf(node: &Node) -> bool {
    matches!(node.data, Data::Leaf { .. } | Data::Bucket { .. })
}

fn is_single_slot_node(node: &Node) -> bool {
    matches!(&node.data, Data::Leaf { .. })
        || matches!(&node.data, Data::Bucket { slots, .. } if slots.len() == 1)
}

fn remove_at(
    link: &mut Link,
    budget: &Rc<LocalBudget>,
    hash: u64,
    slot: usize,
    depth: u32,
    commit: impl FnOnce() -> Result<(), HeapError>,
) -> Result<bool, HeapError> {
    if is_single_slot_node(link) {
        commit()?;
        return Ok(true);
    }
    if let Data::Branch { bitmap, children } = &link.data {
        let bit = bit_at(hash, depth);
        let at = index(*bitmap, bit);
        if is_single_slot_node(&children[at]) {
            if children.len() == 1 {
                commit()?;
                return Ok(true);
            }
            if children.len() == 2 && is_collapsible_leaf(&children[1 - at]) {
                let survivor = Rc::clone(&children[1 - at]);
                commit()?;
                *link = survivor;
                return Ok(false);
            }
        }
    }
    let outcome = edit_node(link, budget, 0, |node| {
        match &mut node.data {
            Data::Leaf { .. } => {
                unreachable!("leaf handled before edit")
            }
            Data::Bucket { hash, slots } => {
                commit()?;
                slots.retain(|stored| *stored != slot);
                node.charge.shrink(size_of::<usize>());
                if slots.len() == 1 {
                    let remaining = slots[0];
                    node.data = Data::Leaf {
                        hash: *hash,
                        slot: remaining,
                    };
                }
            }
            Data::Branch { bitmap, children } => {
                let bit = bit_at(hash, depth);
                let at = index(*bitmap, bit);
                if remove_at(&mut children[at], budget, hash, slot, depth + 1, commit)? {
                    children.remove(at);
                    *bitmap &= !bit;
                    node.charge.shrink(size_of::<Link>());
                    if children.is_empty() {
                        return Ok(RemoveResult::Empty);
                    }
                    if children.len() == 1 && is_collapsible_leaf(&children[0]) {
                        return Ok(RemoveResult::Collapse(Rc::clone(&children[0])));
                    }
                }
            }
        }
        Ok(RemoveResult::Kept)
    })?;
    match outcome {
        RemoveResult::Kept => Ok(false),
        RemoveResult::Empty => Ok(true),
        RemoveResult::Collapse(sole) => {
            *link = sole;
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeapBudget;

    #[test]
    fn remove_collapses_single_child_branches_and_releases_charges() -> Result<(), HeapError> {
        let budget = Rc::new(LocalBudget::new(HeapBudget::new(1024 * 1024)));
        let mut map = Hamt::default();
        for i in 0..16usize {
            let hash = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            map.insert(&budget, hash, i, || Ok(()))?;
        }
        let shared = map.clone();
        for i in 0..15usize {
            let hash = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            map.remove(&budget, hash, i, || Ok(()))?;
        }
        let sole_hash = 15u64.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        assert!(matches!(map.get_hit(sole_hash), HamtHit::One(15)));
        assert!(matches!(
            map.0.as_ref().map(|n| &n.data),
            Some(Data::Leaf { slot: 15, .. })
        ));
        drop(shared);
        drop(map);
        assert_eq!(budget.shared.used(), 0);
        Ok(())
    }
}
