use std::rc::Rc;

use crate::rrb::Charge;
use crate::{HeapError, LocalBudget, OBJECT_OVERHEAD};

type Link = Rc<Node>;

#[derive(Clone, Default)]
pub(crate) struct Hamt(Option<Link>);

#[derive(Clone)]
struct Node {
    charge: Rc<Charge>,
    data: Data,
}

#[derive(Clone)]
enum Data {
    Bucket { hash: u64, slots: Vec<usize> },
    Branch { bitmap: u32, children: Vec<Link> },
}

impl Node {
    fn new(budget: &Rc<LocalBudget>, data: Data) -> Result<Link, HeapError> {
        let payload = match &data {
            Data::Bucket { slots, .. } => slots.len() * size_of::<usize>(),
            Data::Branch { children, .. } => children.len() * size_of::<Link>(),
        };
        let charge = Rc::new(Charge::new(budget, OBJECT_OVERHEAD + payload)?);
        Ok(Rc::new(Self { charge, data }))
    }
}

impl Hamt {
    pub(crate) fn get(&self, hash: u64) -> &[usize] {
        let mut current = self.0.as_deref();
        let mut depth = 0;
        while let Some(node) = current {
            match &node.data {
                Data::Bucket {
                    hash: stored,
                    slots,
                } => {
                    return if hash == *stored { slots } else { &[] };
                }
                Data::Branch { bitmap, children } => {
                    let bit = bit_at(hash, depth);
                    if bit & bitmap == 0 {
                        return &[];
                    }
                    current = Some(&children[index(*bitmap, bit)]);
                    depth += 1;
                }
            }
        }
        &[]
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
                let node = bucket(budget, hash, slot)?;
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

fn bit_at(hash: u64, depth: u32) -> u32 {
    1 << ((hash >> (depth * 5)) & 31)
}

fn index(bitmap: u32, bit: u32) -> usize {
    (bitmap & (bit - 1)).count_ones() as usize
}

fn bucket(budget: &Rc<LocalBudget>, hash: u64, slot: usize) -> Result<Link, HeapError> {
    Node::new(
        budget,
        Data::Bucket {
            hash,
            slots: vec![slot],
        },
    )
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
        let extra = node.charge.reserve(extra)?;
        let result = edit(node)?;
        node.charge.merge(extra);
        return Ok(result);
    }
    let charge = Rc::new(Charge::new(budget, link.charge.bytes() + extra)?);
    let mut copy = Rc::clone(link);
    let node = Rc::make_mut(&mut copy);
    node.charge = charge;
    let result = edit(node)?;
    *link = copy;
    Ok(result)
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
        Data::Bucket { hash: stored, .. } if *stored != hash => {
            let new = bucket(budget, hash, slot)?;
            let branched = fork(link, *stored, new, hash, depth, budget)?;
            commit()?;
            *link = branched;
            Ok(())
        }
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
                    let child = bucket(budget, hash, slot)?;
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
    if matches!(&link.data, Data::Bucket { slots, .. } if slots.len() == 1) {
        commit()?;
        return Ok(true);
    }
    edit_node(link, budget, 0, |node| {
        match &mut node.data {
            Data::Bucket { slots, .. } => {
                commit()?;
                slots.retain(|stored| *stored != slot);
                node.charge.shrink(size_of::<usize>());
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
