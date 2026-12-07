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

fn remove_at(
    link: &mut Link,
    budget: &Rc<LocalBudget>,
    hash: u64,
    slot: usize,
    depth: u32,
    commit: impl FnOnce() -> Result<(), HeapError>,
) -> Result<bool, HeapError> {
    if matches!(&link.data, Data::Leaf { .. })
        || matches!(&link.data, Data::Bucket { slots, .. } if slots.len() == 1)
    {
        commit()?;
        return Ok(true);
    }
    edit_node(link, budget, 0, |node| {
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
                    return Ok(children.is_empty());
                }
            }
        }
        Ok(false)
    })
}
