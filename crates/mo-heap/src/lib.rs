#![forbid(unsafe_code)]

pub mod bigint;
pub mod decimal;
pub mod equal;
pub mod float;
mod hamt;
pub mod hash;
pub mod print;
pub mod rrb;
pub mod saved;
pub mod table;

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BigIntSign, Capability, CaseShape, LayoutKind, NO_INDEX};
use mo_def::limits::{MO_LIMIT_COLLECTION_SIZE, MO_LIMIT_VALUE_BYTES};

use crate::hash::inline_payload_to_value;
use crate::rrb::{End, MoList};
use crate::table::{MoMap, MoSet};

const OBJECT_OVERHEAD: usize = 64;
const CELL_SIZE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapError {
    OutOfMemory,
}

#[derive(Debug)]
struct CreditEntry {
    unused: Weak<AtomicIsize>,
    owner: Weak<BudgetInner>,
}

#[derive(Debug, Default)]
struct BudgetInner {
    used: AtomicUsize,
    reserved: AtomicUsize,
    credits: Mutex<Vec<CreditEntry>>,
    peak: AtomicUsize,
    limit: AtomicUsize,
    scratch_used: AtomicUsize,
    scratch_peak: AtomicUsize,
    alloc_count: AtomicU64,
    parent: Option<HeapBudget>,
}

impl Drop for BudgetInner {
    fn drop(&mut self) {
        let mut cursor = self.parent.take();
        while let Some(budget) = cursor {
            match Arc::try_unwrap(budget.inner) {
                Ok(mut inner) => cursor = inner.parent.take(),
                Err(_) => break,
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct HeapBudget {
    inner: Arc<BudgetInner>,
}

impl BudgetInner {
    fn with_limit(limit: usize, parent: Option<HeapBudget>) -> Self {
        Self {
            used: AtomicUsize::new(0),
            reserved: AtomicUsize::new(0),
            credits: Mutex::new(Vec::new()),
            peak: AtomicUsize::new(0),
            limit: AtomicUsize::new(limit),
            scratch_used: AtomicUsize::new(0),
            scratch_peak: AtomicUsize::new(0),
            alloc_count: AtomicU64::new(0),
            parent,
        }
    }
}

impl HeapBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            inner: Arc::new(BudgetInner::with_limit(limit, None)),
        }
    }

    pub fn child(&self, limit: usize) -> Self {
        let clamped = limit.min(self.limit());
        Self {
            inner: Arc::new(BudgetInner::with_limit(clamped, Some(self.clone()))),
        }
    }

    fn root(&self) -> &Self {
        let mut cur = self;
        while let Some(ref parent) = cur.inner.parent {
            cur = parent;
        }
        cur
    }

    pub fn same_budget(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn used(&self) -> usize {
        self.inner.used.load(Ordering::Relaxed)
    }

    pub fn peak(&self) -> usize {
        self.inner.peak.load(Ordering::Relaxed)
    }

    pub fn limit(&self) -> usize {
        self.inner.limit.load(Ordering::Relaxed)
    }

    pub fn set_limit(&self, limit: usize) {
        let mut credits = self
            .root()
            .inner
            .credits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Self::reclaim_credits(&mut credits);
        self.inner.limit.store(limit, Ordering::Relaxed);
    }

    pub fn scratch_used(&self) -> usize {
        self.inner.scratch_used.load(Ordering::Relaxed)
    }

    pub fn scratch_peak(&self) -> usize {
        self.inner.scratch_peak.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn alloc_count(&self) -> u64 {
        self.inner.alloc_count.load(Ordering::Relaxed)
    }

    pub(crate) fn record_alloc(&self) {
        let mut cur = Some(self);
        while let Some(node) = cur {
            node.inner.alloc_count.fetch_add(1, Ordering::Relaxed);
            cur = node.inner.parent.as_ref();
        }
    }

    fn max_available_up_chain(&self) -> usize {
        let mut avail = self
            .limit()
            .saturating_sub(self.inner.reserved.load(Ordering::Relaxed));
        let mut cur = self.inner.parent.as_ref();
        while let Some(node) = cur {
            let node_avail = node
                .limit()
                .saturating_sub(node.inner.reserved.load(Ordering::Relaxed));
            avail = avail.min(node_avail);
            cur = node.inner.parent.as_ref();
        }
        avail
    }

    fn reserve_exact(&self, bytes: usize) -> Result<(), HeapError> {
        let mut current = self.inner.reserved.load(Ordering::Relaxed);
        loop {
            let available = self.limit().saturating_sub(current);
            if bytes > available {
                return Err(HeapError::OutOfMemory);
            }
            match self.inner.reserved.compare_exchange_weak(
                current,
                current + bytes,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
        if let Some(ref parent) = self.inner.parent
            && let Err(err) = parent.reserve_exact(bytes)
        {
            self.inner.reserved.fetch_sub(bytes, Ordering::Relaxed);
            return Err(err);
        }
        Ok(())
    }

    fn reserve(&self, bytes: usize, quantum: usize) -> Result<usize, HeapError> {
        let target = quantum.max(bytes);
        if target > bytes {
            let avail = self.max_available_up_chain();
            let desired = avail.min(target);
            if desired >= bytes && self.reserve_exact(desired).is_ok() {
                return Ok(desired);
            }
        }
        self.reserve_exact(bytes)?;
        Ok(bytes)
    }

    fn release_reserved_inner(start: &BudgetInner, bytes: usize) {
        if bytes == 0 {
            return;
        }
        start.reserved.fetch_sub(bytes, Ordering::Relaxed);
        let mut cur = start.parent.as_ref();
        while let Some(node) = cur {
            node.inner.reserved.fetch_sub(bytes, Ordering::Relaxed);
            cur = node.inner.parent.as_ref();
        }
    }

    fn release_reserved_up_chain(&self, bytes: usize) {
        Self::release_reserved_inner(&self.inner, bytes);
    }

    fn reclaim_credits(credits: &mut Vec<CreditEntry>) {
        credits.retain(|entry| {
            let (Some(credit), Some(owner)) = (entry.unused.upgrade(), entry.owner.upgrade())
            else {
                return false;
            };
            if let Ok(unused) = credit.try_update(Ordering::Relaxed, Ordering::Relaxed, |unused| {
                (unused > 0).then_some(0)
            }) {
                Self::release_reserved_inner(&owner, unused as usize);
            }
            true
        });
    }

    fn record_charge(&self, bytes: usize) {
        let mut cur = Some(self);
        while let Some(node) = cur {
            let next = node.inner.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
            if next > node.peak() {
                node.inner.peak.fetch_max(next, Ordering::Relaxed);
            }
            cur = node.inner.parent.as_ref();
        }
    }

    pub fn charge(&self, bytes: usize) -> Result<(), HeapError> {
        if bytes == 0 {
            return Ok(());
        }
        if self.reserve(bytes, bytes).is_err() {
            let mut credits = self
                .root()
                .inner
                .credits
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Self::reclaim_credits(&mut credits);
            self.reserve(bytes, bytes)?;
        }
        self.record_charge(bytes);
        Ok(())
    }

    pub fn release(&self, bytes: usize) {
        if bytes != 0 {
            let mut cur = Some(self);
            while let Some(node) = cur {
                node.inner.used.fetch_sub(bytes, Ordering::Relaxed);
                node.inner.reserved.fetch_sub(bytes, Ordering::Relaxed);
                cur = node.inner.parent.as_ref();
            }
        }
    }

    pub fn can_charge(&self, bytes: usize) -> bool {
        let mut cur = Some(self);
        while let Some(node) = cur {
            let used = node.inner.used.load(Ordering::Relaxed);
            let limit = node.inner.limit.load(Ordering::Relaxed);
            if !used.checked_add(bytes).is_some_and(|next| next <= limit) {
                return false;
            }
            cur = node.inner.parent.as_ref();
        }
        true
    }
}

#[derive(Debug)]
pub struct BudgetLease {
    budget: HeapBudget,
    bytes: usize,
}

impl BudgetLease {
    pub fn acquire(budget: &HeapBudget, bytes: usize) -> Result<Self, HeapError> {
        budget.charge(bytes)?;
        Ok(Self {
            budget: budget.clone(),
            bytes,
        })
    }

    pub fn try_clone(&self) -> Result<Self, HeapError> {
        Self::acquire(&self.budget, self.bytes)
    }

    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for BudgetLease {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.budget.release(self.bytes);
        }
    }
}

const LOCAL_QUANTUM: usize = 64 * 1024;

pub(crate) struct LocalBudget {
    shared: HeapBudget,
    unused: Arc<AtomicIsize>,
    registered: Cell<bool>,
    exposed: Cell<bool>,
}

impl LocalBudget {
    fn new(shared: HeapBudget) -> Self {
        Self {
            shared,
            unused: Arc::new(AtomicIsize::new(0)),
            registered: Cell::new(false),
            exposed: Cell::new(false),
        }
    }

    #[inline]
    fn is_exclusive(&self) -> bool {
        self.shared.inner.parent.is_none()
            && !self.registered.get()
            && !self.exposed.get()
            && Arc::strong_count(&self.shared.inner) == 1
    }

    #[inline]
    pub(crate) fn charge(&self, bytes: usize) -> Result<(), HeapError> {
        if bytes == 0 {
            return Ok(());
        }
        if self.is_exclusive() {
            let inner = &self.shared.inner;
            let used = inner.used.load(Ordering::Relaxed);
            let limit = inner.limit.load(Ordering::Relaxed);
            let Some(next) = used.checked_add(bytes) else {
                return Err(HeapError::OutOfMemory);
            };
            if next > limit {
                return Err(HeapError::OutOfMemory);
            }
            inner.used.store(next, Ordering::Relaxed);
            inner.reserved.store(next, Ordering::Relaxed);
            if next > inner.peak.load(Ordering::Relaxed) {
                inner.peak.store(next, Ordering::Relaxed);
            }
            return Ok(());
        }
        if bytes <= LOCAL_QUANTUM && self.unused.load(Ordering::Relaxed) >= bytes as isize {
            let prior = self.unused.fetch_sub(bytes as isize, Ordering::Relaxed);
            if prior >= bytes as isize {
                self.shared.record_charge(bytes);
                return Ok(());
            }
            self.unused.fetch_add(bytes as isize, Ordering::Relaxed);
        }

        let mut credits = self
            .shared
            .root()
            .inner
            .credits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let remainder = self.unused.swap(0, Ordering::Relaxed);
        if remainder > 0 {
            self.shared.release_reserved_up_chain(remainder as usize);
        }
        let grant = match self.shared.reserve(bytes, LOCAL_QUANTUM) {
            Ok(grant) => grant,
            Err(_) => {
                HeapBudget::reclaim_credits(&mut credits);
                self.shared.reserve(bytes, LOCAL_QUANTUM)?
            }
        };
        if grant > bytes && !self.registered.replace(true) {
            credits.retain(|entry| entry.unused.strong_count() != 0);
            credits.push(CreditEntry {
                unused: Arc::downgrade(&self.unused),
                owner: Arc::downgrade(&self.shared.inner),
            });
        }
        self.unused
            .store((grant - bytes) as isize, Ordering::Relaxed);
        self.shared.record_charge(bytes);
        Ok(())
    }

    #[inline]
    pub(crate) fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if self.is_exclusive() {
            let inner = &self.shared.inner;
            let used = inner.used.load(Ordering::Relaxed);
            let reserved = inner.reserved.load(Ordering::Relaxed);
            inner.used.store(used - bytes, Ordering::Relaxed);
            inner.reserved.store(reserved - bytes, Ordering::Relaxed);
            return;
        }
        self.shared.release(bytes);
    }

    fn can_charge(&self, bytes: usize) -> bool {
        self.shared.can_charge(bytes)
    }

    #[inline]
    pub(crate) fn record_alloc(&self) {
        if self.is_exclusive() {
            let inner = &self.shared.inner;
            let count = inner.alloc_count.load(Ordering::Relaxed);
            inner.alloc_count.store(count + 1, Ordering::Relaxed);
            return;
        }
        self.shared.record_alloc();
    }
}

impl Drop for LocalBudget {
    fn drop(&mut self) {
        let unused = self.unused.swap(0, Ordering::Relaxed);
        if unused > 0 {
            self.shared.release_reserved_up_chain(unused as usize);
        }
        if self.registered.get()
            && let Ok(mut credits) = self.shared.root().inner.credits.try_lock()
        {
            credits.retain(|entry| entry.unused.as_ptr() != Arc::as_ptr(&self.unused));
        }
    }
}

pub struct ScratchGuard<'a> {
    budget: &'a HeapBudget,
    charged: usize,
}

impl<'a> ScratchGuard<'a> {
    pub fn new(budget: &'a HeapBudget) -> Self {
        Self { budget, charged: 0 }
    }

    pub fn charge(&mut self, bytes: usize) -> Result<(), HeapError> {
        if bytes == 0 {
            return Ok(());
        }
        self.budget.charge(bytes)?;
        self.charged = self.charged.saturating_add(bytes);
        let prev = self
            .budget
            .inner
            .scratch_used
            .fetch_add(bytes, Ordering::Relaxed);
        let next = prev.saturating_add(bytes);
        self.budget
            .inner
            .scratch_peak
            .fetch_max(next, Ordering::Relaxed);
        Ok(())
    }

    pub fn release(&mut self, bytes: usize) {
        let n = bytes.min(self.charged);
        if n != 0 {
            self.budget.release(n);
            let mut cur = self.budget.inner.scratch_used.load(Ordering::Relaxed);
            loop {
                let next = cur.saturating_sub(n);
                match self.budget.inner.scratch_used.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(observed) => cur = observed,
                }
            }
            self.charged -= n;
        }
    }

    pub fn charged(&self) -> usize {
        self.charged
    }
}

impl Drop for ScratchGuard<'_> {
    fn drop(&mut self) {
        self.release(self.charged);
    }
}

pub struct ChargedBytes {
    budget: HeapBudget,
    bytes: Vec<u8>,
}

impl ChargedBytes {
    pub fn new(budget: HeapBudget) -> Self {
        Self {
            budget,
            bytes: Vec::new(),
        }
    }

    pub fn from_vec(budget: HeapBudget, bytes: Vec<u8>) -> Result<Self, HeapError> {
        budget.charge(bytes.len())?;
        Ok(Self { budget, bytes })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    pub fn try_clone(&self) -> Result<Self, HeapError> {
        self.budget.charge(self.bytes.len())?;
        Ok(Self {
            budget: self.budget.clone(),
            bytes: self.bytes.clone(),
        })
    }

    pub fn extend(&mut self, bytes: &[u8]) -> Result<(), HeapError> {
        self.budget.charge(bytes.len())?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    pub fn into_value(mut self) -> Result<Value, HeapError> {
        let total = OBJECT_OVERHEAD
            .checked_add(self.bytes.len())
            .ok_or(HeapError::OutOfMemory)?;
        self.budget.charge(OBJECT_OVERHEAD)?;
        let obj = HeapObj::Bytes(std::mem::take(&mut self.bytes));
        let rc_budget = Rc::new(LocalBudget::new(self.budget.clone()));
        Ok(Value::Ref(heap_node(&rc_budget, total, obj)))
    }
}

impl Drop for ChargedBytes {
    fn drop(&mut self) {
        if !self.bytes.is_empty() {
            self.budget.release(self.bytes.len());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessPid {
    pub mailbox_id: u64,
    pub owner_pid: u64,
    pub scheduler_id: u64,
}

pub struct MailboxHandle {
    pub mailbox_id: u64,
    pub owner_pid: u64,
    pub scheduler_id: u64,
    pub closed: Arc<AtomicBool>,
    pub on_drop: Rc<RefCell<Vec<u64>>>,
}

impl Drop for MailboxHandle {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.on_drop.borrow_mut().push(self.mailbox_id);
        }
    }
}

#[derive(Clone)]
pub struct CapabilityObj {
    pub kind: Capability,
    pub type_idx: u32,
    pub inner: Rc<dyn Any>,
}

impl CapabilityObj {
    fn identity(&self) -> u64 {
        assert!(matches!(
            self.kind,
            Capability::MonitorRef | Capability::ProcessId
        ));
        match self.inner.downcast_ref::<u64>() {
            Some(id) => *id,
            None => unreachable!("process identity"),
        }
    }
}

#[derive(Clone)]
pub enum HeapObj {
    Text(String),
    Bytes(Vec<u8>),
    BigInt {
        sign: BigIntSign,
        magnitude: Vec<u8>,
    },
    Tuple {
        layout: u32,
        fields: Vec<Value>,
    },
    Record {
        layout: u32,
        fields: Vec<Value>,
    },
    CaseBlock {
        layout: u32,
        fields: Vec<Value>,
    },
    Closure {
        layout: u32,
        function: u32,
        captures: Vec<Value>,
    },
    Decimal(i128),
    Range(i64, i64),
    List(MoList<Value>),
    Map(MoMap),
    Set(MoSet),
    Capability(CapabilityObj),
}

pub struct HeapNode {
    immortal: Cell<bool>,
    hash_cache: Cell<Option<u64>>,
    charged_bytes: Cell<usize>,
    budget: Rc<LocalBudget>,
    obj: HeapObj,
}

fn heap_node(budget: &Rc<LocalBudget>, total: usize, obj: HeapObj) -> HeapRef {
    budget.record_alloc();
    HeapRef(Rc::new(HeapNode {
        immortal: Cell::new(false),
        hash_cache: Cell::new(None),
        charged_bytes: Cell::new(total),
        budget: Rc::clone(budget),
        obj,
    }))
}

thread_local! {
    static DROP_QUEUE: RefCell<Option<Vec<Value>>> = const { RefCell::new(None) };
}

struct DropQueueGuard;

impl Drop for DropQueueGuard {
    fn drop(&mut self) {
        DROP_QUEUE.with(|q| *q.borrow_mut() = None);
    }
}

impl Drop for HeapNode {
    fn drop(&mut self) {
        if !self.immortal.get() {
            self.budget.release(self.charged_bytes.get());
        }

        let mut children = Vec::new();
        match &mut self.obj {
            HeapObj::Tuple { fields, .. }
            | HeapObj::Record { fields, .. }
            | HeapObj::CaseBlock { fields, .. } => {
                for value in fields.drain(..) {
                    if value.needs_drop() {
                        children.push(value);
                    }
                }
            }
            HeapObj::Closure { captures, .. } => {
                for value in captures.drain(..) {
                    if value.needs_drop() {
                        children.push(value);
                    }
                }
            }
            HeapObj::List(items) => {
                items.drain_unique(|value| {
                    if value.needs_drop() {
                        children.push(value);
                    }
                });
            }
            HeapObj::Map(map) => {
                map.drain_values(&mut children);
            }
            HeapObj::Set(set) => {
                set.drain_values(&mut children);
            }
            HeapObj::Text(_)
            | HeapObj::Bytes(_)
            | HeapObj::BigInt { .. }
            | HeapObj::Decimal(_)
            | HeapObj::Range(..)
            | HeapObj::Capability(_) => return,
        }
        if children.is_empty() {
            return;
        }

        let queued = DROP_QUEUE.with(|q| {
            let mut borrow = q.borrow_mut();
            if let Some(vec) = borrow.as_mut() {
                vec.append(&mut children);
                true
            } else {
                *borrow = Some(children);
                false
            }
        });
        if queued {
            return;
        }

        let _guard = DropQueueGuard;
        while let Some(val) = DROP_QUEUE.with(|q| q.borrow_mut().as_mut().and_then(Vec::pop)) {
            drop(val);
        }
    }
}

#[derive(Clone)]
pub struct HeapRef(Rc<HeapNode>);

impl HeapRef {
    pub fn obj(&self) -> &HeapObj {
        &self.0.obj
    }

    pub fn is_immortal(&self) -> bool {
        self.0.immortal.get()
    }

    pub fn strong_count(&self) -> usize {
        Rc::strong_count(&self.0)
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn node_id(&self) -> usize {
        std::ptr::from_ref(self.0.as_ref()) as usize
    }

    pub fn can_mutate_in_place(&self) -> bool {
        !self.0.immortal.get() && Rc::strong_count(&self.0) == 1
    }

    pub fn get_mut_unique(&mut self) -> Option<&mut HeapObj> {
        if self.0.immortal.get() {
            return None;
        }
        Rc::get_mut(&mut self.0).map(|node| {
            node.hash_cache.set(None);
            &mut node.obj
        })
    }

    pub fn cached_hash(&self) -> Option<u64> {
        self.0.hash_cache.get()
    }

    pub fn set_cached_hash(&self, h: Option<u64>) {
        self.0.hash_cache.set(h);
    }

    pub fn update_charge(&self, new_bytes: usize) -> Result<(), HeapError> {
        assert!(
            !self.0.immortal.get(),
            "cannot update charge on an immortal HeapRef"
        );
        let old = self.0.charged_bytes.get();
        if new_bytes > old {
            self.0.budget.charge(new_bytes - old)?;
        } else {
            self.0.budget.release(old - new_bytes);
        }
        self.0.charged_bytes.set(new_bytes);
        Ok(())
    }

    pub fn layout_index(&self) -> Option<u32> {
        match &self.0.obj {
            HeapObj::Tuple { layout, .. }
            | HeapObj::Record { layout, .. }
            | HeapObj::CaseBlock { layout, .. }
            | HeapObj::Closure { layout, .. } => Some(*layout),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum InlinePayload {
    Empty,
    Unit,
    Bool(bool),
    Byte(u8),
    Int(i64),
    Float(f64),
    Char(char),
    Time(i64),
    Duration(i64),
    Tag(u32),
}

#[derive(Clone, Copy)]
pub struct InlineChoiceTag(u32);

impl InlineChoiceTag {
    pub fn tag(self) -> u32 {
        self.0 & 0xffff
    }

    #[expect(
        clippy::expect_used,
        reason = "inline Char bits originate from a Rust char"
    )]
    pub fn payload(self, bits: u64) -> InlinePayload {
        match self.0 >> 16 {
            0 => InlinePayload::Empty,
            1 => InlinePayload::Unit,
            2 => InlinePayload::Bool(bits != 0),
            3 => InlinePayload::Byte(bits as u8),
            4 => InlinePayload::Int(bits as i64),
            5 => InlinePayload::Float(f64::from_bits(bits)),
            6 => InlinePayload::Char(char::from_u32(bits as u32).expect("valid char")),
            7 => InlinePayload::Time(bits as i64),
            8 => InlinePayload::Duration(bits as i64),
            9 => InlinePayload::Tag(bits as u32),
            _ => unreachable!("inline choice payload kind originates from InlinePayload"),
        }
    }
}

const _: () = assert!(mo_def::limits::MO_LIMIT_CHOICE_CASES <= u16::MAX as u64);

#[derive(Clone)]
pub struct ReuseToken {
    pub layout: u32,
    pub slot: Option<HeapRef>,
}

#[derive(Clone)]
pub enum Value {
    Unit,
    Bool(bool),
    Byte(u8),
    Int(i64),
    Float(f64),
    Char(char),
    Time(i64),
    Duration(i64),
    DecimalSmall(i64),
    DecimalWide(HeapRef),
    RangeSmall(i32, i32),
    RangeWide(HeapRef),
    ChoiceInline { tag: InlineChoiceTag, bits: u64 },
    ChoiceRef { tag: u32, payload: HeapRef },
    Ref(HeapRef),
    TokenEmpty(u32),
    TokenSlot { layout: u32, slot: HeapRef },
}

const _: () = assert!(std::mem::size_of::<Value>() == 16);

#[expect(
    clippy::panic,
    reason = "verified bytecode guarantees runtime Value matches the static register type"
)]
impl Value {
    #[inline]
    pub(crate) fn needs_drop(&self) -> bool {
        matches!(
            self,
            Self::Ref(_)
                | Self::ChoiceRef { .. }
                | Self::DecimalWide(_)
                | Self::RangeWide(_)
                | Self::TokenSlot { .. }
        )
    }

    pub fn as_bool(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            _ => panic!("expected Bool"),
        }
    }

    pub fn as_byte(&self) -> u8 {
        match self {
            Value::Byte(b) => *b,
            _ => panic!("expected Byte"),
        }
    }

    pub fn as_int(&self) -> i64 {
        match self {
            Value::Int(n) => *n,
            _ => panic!("expected Int"),
        }
    }

    pub fn as_float(&self) -> f64 {
        match self {
            Value::Float(x) => *x,
            _ => panic!("expected Float"),
        }
    }

    pub fn as_char(&self) -> char {
        match self {
            Value::Char(c) => *c,
            _ => panic!("expected Char"),
        }
    }

    pub fn as_time(&self) -> i64 {
        match self {
            Value::Time(t) => *t,
            _ => panic!("expected Time"),
        }
    }

    pub fn as_duration(&self) -> i64 {
        match self {
            Value::Duration(d) => *d,
            _ => panic!("expected Duration"),
        }
    }

    pub fn as_decimal(&self) -> i128 {
        self.try_decimal()
            .unwrap_or_else(|| panic!("expected Decimal"))
    }

    pub fn try_decimal(&self) -> Option<i128> {
        match self {
            Value::DecimalSmall(d) => Some(i128::from(*d)),
            Value::DecimalWide(r) if let HeapObj::Decimal(d) = r.obj() => Some(*d),
            _ => None,
        }
    }

    pub fn as_range(&self) -> (i64, i64) {
        self.try_range().unwrap_or_else(|| panic!("expected Range"))
    }

    pub fn try_range(&self) -> Option<(i64, i64)> {
        match self {
            Value::RangeSmall(start, end) => Some((i64::from(*start), i64::from(*end))),
            Value::RangeWide(r) if let HeapObj::Range(start, end) = r.obj() => Some((*start, *end)),
            _ => None,
        }
    }

    pub fn as_tag(&self) -> u32 {
        match self {
            Value::ChoiceInline { tag: choice, .. } => choice.tag(),
            Value::ChoiceRef { tag, .. } => *tag,
            _ => panic!("expected Choice"),
        }
    }

    pub fn as_heap_ref(&self) -> &HeapRef {
        match self {
            Value::Ref(r) => r,
            _ => panic!("expected Ref"),
        }
    }

    pub fn as_text(&self) -> &str {
        match self.as_heap_ref().obj() {
            HeapObj::Text(s) => s.as_str(),
            _ => panic!("expected Text"),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self.as_heap_ref().obj() {
            HeapObj::Bytes(b) => b.as_slice(),
            _ => panic!("expected Bytes"),
        }
    }

    pub fn as_bigint(&self) -> (BigIntSign, &[u8]) {
        match self.as_heap_ref().obj() {
            HeapObj::BigInt { sign, magnitude } => (*sign, magnitude.as_slice()),
            _ => panic!("expected BigInt"),
        }
    }

    pub fn as_list(&self) -> &MoList<Value> {
        match self.as_heap_ref().obj() {
            HeapObj::List(l) => l,
            _ => panic!("expected List"),
        }
    }

    pub fn as_map(&self) -> &MoMap {
        match self.as_heap_ref().obj() {
            HeapObj::Map(m) => m,
            _ => panic!("expected Map"),
        }
    }

    pub fn as_set(&self) -> &MoSet {
        match self.as_heap_ref().obj() {
            HeapObj::Set(s) => s,
            _ => panic!("expected Set"),
        }
    }

    pub fn as_capability(&self) -> &CapabilityObj {
        match self.as_heap_ref().obj() {
            HeapObj::Capability(c) => c,
            _ => panic!("expected Capability"),
        }
    }

    pub fn inline_choice(tag: u32, payload: InlinePayload) -> Self {
        assert!(u16::try_from(tag).is_ok(), "verified choice tag fits u16");
        let (kind, bits) = match payload {
            InlinePayload::Empty => (0, 0),
            InlinePayload::Unit => (1, 0),
            InlinePayload::Bool(b) => (2, u64::from(b)),
            InlinePayload::Byte(b) => (3, u64::from(b)),
            InlinePayload::Int(n) => (4, n as u64),
            InlinePayload::Float(x) => (5, x.to_bits()),
            InlinePayload::Char(c) => (6, u64::from(u32::from(c))),
            InlinePayload::Time(t) => (7, t as u64),
            InlinePayload::Duration(d) => (8, d as u64),
            InlinePayload::Tag(t) => (9, u64::from(t)),
        };
        Self::ChoiceInline {
            tag: InlineChoiceTag(tag | (kind << 16)),
            bits,
        }
    }

    pub fn from_token(token: ReuseToken) -> Self {
        match token.slot {
            Some(slot) => Self::TokenSlot {
                layout: token.layout,
                slot,
            },
            None => Self::TokenEmpty(token.layout),
        }
    }

    pub fn into_token(self) -> Option<ReuseToken> {
        match self {
            Self::TokenSlot { layout, slot } => Some(ReuseToken {
                layout,
                slot: Some(slot),
            }),
            Self::TokenEmpty(layout) => Some(ReuseToken { layout, slot: None }),
            _ => None,
        }
    }

    fn to_inline_payload(&self) -> InlinePayload {
        match self {
            Value::Unit => InlinePayload::Unit,
            Value::Bool(b) => InlinePayload::Bool(*b),
            Value::Byte(b) => InlinePayload::Byte(*b),
            Value::Int(n) => InlinePayload::Int(*n),
            Value::Float(x) => InlinePayload::Float(*x),
            Value::Char(c) => InlinePayload::Char(*c),
            Value::Time(t) => InlinePayload::Time(*t),
            Value::Duration(d) => InlinePayload::Duration(*d),
            Value::ChoiceInline { tag: choice, .. } => InlinePayload::Tag(choice.tag()),
            _ => panic!("value cannot be stored as inline choice payload"),
        }
    }
}

const DEFAULT_HASH_KEY: [u64; 2] = [0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908];

fn process_hash_key() -> [u64; 2] {
    static KEY: OnceLock<[u64; 2]> = OnceLock::new();
    *KEY.get_or_init(|| {
        let mut raw = [0u8; 16];
        if getrandom::fill(&mut raw).is_ok() {
            let mut k0 = [0u8; 8];
            let mut k1 = [0u8; 8];
            k0.copy_from_slice(&raw[..8]);
            k1.copy_from_slice(&raw[8..]);
            [u64::from_le_bytes(k0), u64::from_le_bytes(k1)]
        } else {
            DEFAULT_HASH_KEY
        }
    })
}

pub struct Heap {
    budget: Rc<LocalBudget>,
    hash_key: [u64; 2],
    reuse_hits: Cell<u64>,
    reuse_misses: Cell<u64>,
}

#[expect(
    clippy::panic,
    clippy::expect_used,
    reason = "verified bytecode guarantees heap object kinds, case shapes, and unique reuse tokens"
)]
impl Heap {
    pub fn new(limit: usize) -> Self {
        Self::new_with_hash_key(limit, process_hash_key())
    }

    pub fn new_with_hash_key(limit: usize, hash_key: [u64; 2]) -> Self {
        Self::with_budget_and_hash_key(HeapBudget::new(limit), hash_key)
    }

    pub fn with_budget(budget: HeapBudget) -> Self {
        Self::with_budget_and_hash_key(budget, process_hash_key())
    }

    pub fn with_budget_and_hash_key(budget: HeapBudget, hash_key: [u64; 2]) -> Self {
        Self {
            budget: Rc::new(LocalBudget::new(budget)),
            hash_key,
            reuse_hits: Cell::new(0),
            reuse_misses: Cell::new(0),
        }
    }

    pub fn budget(&self) -> &HeapBudget {
        if !self.budget.exposed.replace(true) {
            std::sync::atomic::fence(Ordering::Release);
        }
        &self.budget.shared
    }

    pub fn check_alloc_bytes(&self, payload_bytes: usize) -> Result<(), HeapError> {
        let total = OBJECT_OVERHEAD
            .checked_add(payload_bytes)
            .ok_or(HeapError::OutOfMemory)?;
        if !self.budget.can_charge(total) {
            return Err(HeapError::OutOfMemory);
        }
        Ok(())
    }

    pub fn hash_key(&self) -> [u64; 2] {
        self.hash_key
    }

    #[must_use]
    pub fn alloc_count(&self) -> u64 {
        self.budget.shared.alloc_count()
    }

    #[must_use]
    pub fn reuse_hits(&self) -> u64 {
        self.reuse_hits.get()
    }

    #[must_use]
    pub fn reuse_misses(&self) -> u64 {
        self.reuse_misses.get()
    }

    fn record_reuse_hit(&self) {
        self.reuse_hits.set(self.reuse_hits.get().wrapping_add(1));
    }

    fn record_reuse_miss(&self) {
        self.reuse_misses
            .set(self.reuse_misses.get().wrapping_add(1));
    }

    fn alloc_node(&self, payload_bytes: usize, obj: HeapObj) -> Result<HeapRef, HeapError> {
        let total = OBJECT_OVERHEAD
            .checked_add(payload_bytes)
            .ok_or(HeapError::OutOfMemory)?;
        self.budget.charge(total)?;
        Ok(heap_node(&self.budget, total, obj))
    }

    pub fn decimal(&self, value: i128) -> Result<Value, HeapError> {
        match i64::try_from(value) {
            Ok(small) => Ok(Value::DecimalSmall(small)),
            Err(_) => Ok(Value::DecimalWide(
                self.alloc_node(16, HeapObj::Decimal(value))?,
            )),
        }
    }

    pub fn range(&self, start: i64, end: i64) -> Result<Value, HeapError> {
        match (i32::try_from(start), i32::try_from(end)) {
            (Ok(start), Ok(end)) => Ok(Value::RangeSmall(start, end)),
            _ => Ok(Value::RangeWide(
                self.alloc_node(16, HeapObj::Range(start, end))?,
            )),
        }
    }

    pub fn alloc_text(&self, s: String) -> Result<Value, HeapError> {
        let len = s.len();
        Ok(Value::Ref(self.alloc_node(len, HeapObj::Text(s))?))
    }

    pub fn alloc_bytes(&self, bytes: Vec<u8>) -> Result<Value, HeapError> {
        let len = bytes.len();
        Ok(Value::Ref(self.alloc_node(len, HeapObj::Bytes(bytes))?))
    }

    pub fn alloc_bigint(&self, sign: BigIntSign, magnitude: Vec<u8>) -> Result<Value, HeapError> {
        if (magnitude.len() as u64) > MO_LIMIT_VALUE_BYTES {
            return Err(HeapError::OutOfMemory);
        }
        assert!(
            crate::bigint::is_canonical(sign, &magnitude),
            "BigInt representation must be canonical"
        );
        let len = magnitude.len() + 8;
        Ok(Value::Ref(
            self.alloc_node(len, HeapObj::BigInt { sign, magnitude })?,
        ))
    }

    pub fn alloc_list(&self, items: VecDeque<Value>) -> Result<Value, HeapError> {
        if items.len() as u64 > MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        self.alloc_list_root(MoList::from_items(&self.budget, items)?)
    }

    pub fn alloc_list_from_vec(&self, items: Vec<Value>) -> Result<Value, HeapError> {
        if items.len() as u64 > MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        self.alloc_list_root(MoList::from_items(&self.budget, items)?)
    }

    fn alloc_list_root(&self, items: MoList<Value>) -> Result<Value, HeapError> {
        Ok(Value::Ref(self.alloc_node(0, HeapObj::List(items))?))
    }

    pub fn alloc_map(&self, map: MoMap) -> Result<Value, HeapError> {
        if map.len() as u64 > MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        Ok(Value::Ref(self.alloc_node(0, HeapObj::Map(map))?))
    }

    pub fn alloc_set(&self, set: MoSet) -> Result<Value, HeapError> {
        if set.len() as u64 > MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        Ok(Value::Ref(self.alloc_node(0, HeapObj::Set(set))?))
    }

    pub fn can_alloc_fields(&self, field_count: usize) -> bool {
        field_count
            .checked_mul(CELL_SIZE)
            .and_then(|bytes| OBJECT_OVERHEAD.checked_add(bytes))
            .is_some_and(|total| self.budget.can_charge(total))
    }

    pub fn can_reuse(&self, slot: Option<&HeapRef>, field_count: usize) -> bool {
        let Some(new_bytes) = field_count
            .checked_mul(CELL_SIZE)
            .and_then(|bytes| OBJECT_OVERHEAD.checked_add(bytes))
        else {
            return false;
        };
        if let Some(slot) = slot {
            let old = slot.0.charged_bytes.get();
            if new_bytes <= old {
                true
            } else {
                self.budget.can_charge(new_bytes - old)
            }
        } else {
            self.budget.can_charge(new_bytes)
        }
    }

    pub fn alloc_capability(
        &self,
        kind: Capability,
        type_idx: u32,
        inner: Rc<dyn Any>,
    ) -> Result<Value, HeapError> {
        Ok(Value::Ref(self.alloc_node(
            64,
            HeapObj::Capability(CapabilityObj {
                kind,
                type_idx,
                inner,
            }),
        )?))
    }

    pub fn alloc_closure(
        &self,
        layout: u32,
        function: u32,
        captures: Vec<Value>,
    ) -> Result<Value, HeapError> {
        let bytes = captures.len().saturating_mul(CELL_SIZE);
        Ok(Value::Ref(self.alloc_node(
            bytes,
            HeapObj::Closure {
                layout,
                function,
                captures,
            },
        )?))
    }

    pub fn construct(
        &self,
        types: &TypeTable,
        layout_idx: u32,
        fields: Vec<Value>,
    ) -> Result<Value, HeapError> {
        let layout = types.layout(layout_idx);
        let bytes = fields.len().saturating_mul(CELL_SIZE);
        match layout.kind {
            LayoutKind::Record => Ok(Value::Ref(self.alloc_node(
                bytes,
                HeapObj::Record {
                    layout: layout_idx,
                    fields,
                },
            )?)),
            LayoutKind::Tuple => Ok(Value::Ref(self.alloc_node(
                bytes,
                HeapObj::Tuple {
                    layout: layout_idx,
                    fields,
                },
            )?)),
            LayoutKind::Case => {
                let block = self.alloc_node(
                    bytes,
                    HeapObj::CaseBlock {
                        layout: layout_idx,
                        fields,
                    },
                )?;
                Ok(Value::ChoiceRef {
                    tag: layout.case_index,
                    payload: block,
                })
            }
            LayoutKind::Closure => {
                panic!("construct does not build closures");
            }
        }
    }

    pub fn make_case(
        &self,
        types: &TypeTable,
        ty: u32,
        tag: u32,
        mut fields: Vec<Value>,
    ) -> Result<Value, HeapError> {
        match types.case_shape(ty, tag) {
            CaseShape::Empty => Ok(Value::inline_choice(tag, InlinePayload::Empty)),
            CaseShape::Inline => {
                let v = fields.pop().expect("inline case has 1 field");
                Ok(Value::inline_choice(tag, v.to_inline_payload()))
            }
            CaseShape::Ref => {
                let v = fields.pop().expect("ref case has 1 field");
                let r = match v {
                    Value::Ref(r) => r,
                    _ => panic!("ref case payload must be a Ref"),
                };
                Ok(Value::ChoiceRef { tag, payload: r })
            }
            CaseShape::Boxed => {
                let layout_idx = types
                    .find_case_layout(ty, tag)
                    .expect("boxed case layout must exist");
                self.construct(types, layout_idx, fields)
            }
        }
    }

    #[inline]
    pub fn make_option(
        &self,
        types: &TypeTable,
        result_ty: u32,
        value: Option<Value>,
    ) -> Result<Value, HeapError> {
        match value {
            None => Ok(Value::inline_choice(0, InlinePayload::Empty)),
            Some(v) => match types.case_shape(result_ty, 1) {
                CaseShape::Empty => Ok(Value::inline_choice(1, InlinePayload::Empty)),
                CaseShape::Inline => Ok(Value::inline_choice(1, v.to_inline_payload())),
                CaseShape::Ref => match v {
                    Value::Ref(r) => Ok(Value::ChoiceRef { tag: 1, payload: r }),
                    _ => panic!("ref case payload must be a Ref"),
                },
                CaseShape::Boxed => self.make_case(types, result_ty, 1, vec![v]),
            },
        }
    }

    #[inline]
    pub fn make_result(
        &self,
        types: &TypeTable,
        result_ty: u32,
        value: Result<Value, Value>,
    ) -> Result<Value, HeapError> {
        let (tag, v) = match value {
            Ok(v) => (0, v),
            Err(e) => (1, e),
        };
        match types.case_shape(result_ty, tag) {
            CaseShape::Empty => Ok(Value::inline_choice(tag, InlinePayload::Empty)),
            CaseShape::Inline => Ok(Value::inline_choice(tag, v.to_inline_payload())),
            CaseShape::Ref => match v {
                Value::Ref(r) => Ok(Value::ChoiceRef { tag, payload: r }),
                _ => panic!("ref case payload must be a Ref"),
            },
            CaseShape::Boxed => self.make_case(types, result_ty, tag, vec![v]),
        }
    }

    pub fn extract_field(&self, object: &Value, field_idx: u32) -> Value {
        let idx = field_idx as usize;
        match object.as_heap_ref().obj() {
            HeapObj::Record { fields, .. }
            | HeapObj::Tuple { fields, .. }
            | HeapObj::CaseBlock { fields, .. } => fields[idx].clone(),
            HeapObj::Closure { captures, .. } => captures[idx].clone(),
            _ => panic!("FIELD on non-aggregate object"),
        }
    }

    pub fn extract_case_field(
        &self,
        types: &TypeTable,
        ty: u32,
        object: &Value,
        case_idx: u32,
        field_idx: u32,
    ) -> Value {
        match types.case_shape(ty, case_idx) {
            CaseShape::Empty => panic!("CASE_FIELD on empty case"),
            CaseShape::Inline => match object {
                Value::ChoiceInline { tag: choice, bits } => {
                    let tag = choice.tag();
                    debug_assert_eq!(tag, case_idx);
                    let fty = types.get(ty).cases[case_idx as usize].fields[0].ty;
                    inline_payload_to_value(choice.payload(*bits), types.get(fty).kind)
                }
                _ => panic!("expected ChoiceInline"),
            },
            CaseShape::Ref => match object {
                Value::ChoiceRef { tag, payload } => {
                    debug_assert_eq!(*tag, case_idx);
                    Value::Ref(payload.clone())
                }
                _ => panic!("expected ChoiceRef"),
            },
            CaseShape::Boxed => match object {
                Value::ChoiceRef { tag, payload } => {
                    debug_assert_eq!(*tag, case_idx);
                    if let HeapObj::CaseBlock { fields, .. } = payload.obj() {
                        fields[field_idx as usize].clone()
                    } else {
                        panic!("expected CaseBlock payload")
                    }
                }
                _ => panic!("expected ChoiceRef"),
            },
        }
    }

    pub fn set_field_owned(
        &self,
        mut object: Value,
        field_idx: u32,
        replacement: Value,
    ) -> Result<Value, HeapError> {
        let idx = field_idx as usize;
        let Value::Ref(ref mut r) = object else {
            panic!("SET_FIELD on non-Ref");
        };
        if let Some(obj) = r.get_mut_unique() {
            match obj {
                HeapObj::Record { fields, .. } | HeapObj::Tuple { fields, .. } => {
                    fields[idx] = replacement;
                    self.record_reuse_hit();
                    return Ok(object);
                }
                _ => panic!("SET_FIELD on non-Record/Tuple"),
            }
        }
        self.record_reuse_miss();
        let (is_record, layout, mut fields) = match r.obj() {
            HeapObj::Record { layout, fields } => (true, *layout, fields.clone()),
            HeapObj::Tuple { layout, fields } => (false, *layout, fields.clone()),
            _ => panic!("SET_FIELD on non-Record/Tuple"),
        };
        fields[idx] = replacement;
        let bytes = fields.len().saturating_mul(CELL_SIZE);
        let new_obj = if is_record {
            HeapObj::Record { layout, fields }
        } else {
            HeapObj::Tuple { layout, fields }
        };
        Ok(Value::Ref(self.alloc_node(bytes, new_obj)?))
    }

    pub fn reset(&self, value: Value) -> ReuseToken {
        let mut r = match value {
            Value::Ref(r) => r,
            Value::ChoiceRef { payload, .. } => payload,
            _ => panic!("RESET on non-reference"),
        };
        let layout = r.layout_index().expect("RESET requires fixed layout");
        if let Some(obj) = r.get_mut_unique() {
            match obj {
                HeapObj::Record { fields, .. }
                | HeapObj::Tuple { fields, .. }
                | HeapObj::CaseBlock { fields, .. } => {
                    fields.clear();
                }
                _ => panic!("RESET on closure or built-in"),
            }
            ReuseToken {
                layout,
                slot: Some(r),
            }
        } else {
            drop(r);
            ReuseToken { layout, slot: None }
        }
    }

    pub fn reuse_owned(
        &self,
        types: &TypeTable,
        mut token: ReuseToken,
        layout_idx: u32,
        fields: Vec<Value>,
    ) -> Result<Value, HeapError> {
        debug_assert_eq!(token.layout, layout_idx);
        let layout = types.layout(layout_idx);
        if let Some(mut slot) = token.slot.take() {
            let new_bytes = OBJECT_OVERHEAD + fields.len().saturating_mul(CELL_SIZE);
            slot.update_charge(new_bytes)?;
            self.record_reuse_hit();
            let obj = slot.get_mut_unique().expect("token slot must be unique");
            let mut reused = match obj {
                HeapObj::Record { fields: old, .. }
                | HeapObj::Tuple { fields: old, .. }
                | HeapObj::CaseBlock { fields: old, .. } => std::mem::take(old),
                _ => Vec::new(),
            };
            let final_fields = if reused.capacity() >= fields.len() {
                reused.clear();
                reused.extend(fields);
                reused
            } else {
                fields
            };
            match layout.kind {
                LayoutKind::Record => {
                    *obj = HeapObj::Record {
                        layout: layout_idx,
                        fields: final_fields,
                    };
                    return Ok(Value::Ref(slot));
                }
                LayoutKind::Tuple => {
                    *obj = HeapObj::Tuple {
                        layout: layout_idx,
                        fields: final_fields,
                    };
                    return Ok(Value::Ref(slot));
                }
                LayoutKind::Case => {
                    *obj = HeapObj::CaseBlock {
                        layout: layout_idx,
                        fields: final_fields,
                    };
                    return Ok(Value::ChoiceRef {
                        tag: layout.case_index,
                        payload: slot,
                    });
                }
                LayoutKind::Closure => panic!("REUSE cannot build closure"),
            }
        }
        self.record_reuse_miss();
        self.construct(types, layout_idx, fields)
    }

    pub fn free_token(&self, mut token: ReuseToken) {
        token.slot = None;
        token.layout = NO_INDEX;
    }

    pub fn make_immortal(&self, value: &Value) {
        let mut stack: Vec<HeapRef> = Vec::new();
        push_if_ref(value, &mut stack);
        while let Some(r) = stack.pop() {
            if r.0.immortal.get() {
                continue;
            }
            r.0.immortal.set(true);
            match r.obj() {
                HeapObj::Tuple { fields, .. }
                | HeapObj::Record { fields, .. }
                | HeapObj::CaseBlock { fields, .. } => {
                    for f in fields {
                        push_if_ref(f, &mut stack);
                    }
                }
                HeapObj::Closure { captures, .. } => {
                    for c in captures {
                        push_if_ref(c, &mut stack);
                    }
                }
                HeapObj::List(items) => {
                    for item in items {
                        push_if_ref(item, &mut stack);
                    }
                }
                HeapObj::Map(map) => {
                    for (k, v) in map.iter() {
                        push_if_ref(k, &mut stack);
                        push_if_ref(v, &mut stack);
                    }
                }
                HeapObj::Set(set) => {
                    for item in set.iter() {
                        push_if_ref(item, &mut stack);
                    }
                }
                HeapObj::Text(_)
                | HeapObj::Bytes(_)
                | HeapObj::BigInt { .. }
                | HeapObj::Decimal(_)
                | HeapObj::Range(..)
                | HeapObj::Capability(_) => {}
            }
        }
    }

    pub fn text_concat(&self, left: &mut Value, right: &Value) -> Result<Value, HeapError> {
        let rhs = right.as_text();
        if rhs.is_empty() {
            return Ok(std::mem::replace(left, Value::Unit));
        }
        let Value::Ref(ref mut r) = *left else {
            panic!("expected Text");
        };
        if r.can_mutate_in_place() {
            let cur_len = match r.obj() {
                HeapObj::Text(s) => s.len(),
                _ => panic!("expected Text"),
            };
            let new_len = cur_len
                .checked_add(rhs.len())
                .ok_or(HeapError::OutOfMemory)?;
            r.update_charge(
                OBJECT_OVERHEAD
                    .checked_add(new_len)
                    .ok_or(HeapError::OutOfMemory)?,
            )?;
            if let Some(HeapObj::Text(s)) = r.get_mut_unique() {
                s.push_str(rhs);
            }
            self.record_reuse_hit();
            return Ok(std::mem::replace(left, Value::Unit));
        }
        self.record_reuse_miss();
        let lhs = left.as_text();
        if lhs.is_empty() {
            let out = right.clone();
            *left = Value::Unit;
            return Ok(out);
        }
        let new_len = lhs
            .len()
            .checked_add(rhs.len())
            .ok_or(HeapError::OutOfMemory)?;
        self.check_alloc_bytes(new_len)?;
        let mut combined = String::with_capacity(new_len);
        combined.push_str(lhs);
        combined.push_str(rhs);
        let out = self.alloc_text(combined)?;
        *left = Value::Unit;
        Ok(out)
    }

    pub fn bytes_push(&self, bytes: &mut Value, byte: u8) -> Result<Value, HeapError> {
        self.bytes_extend(bytes, &[byte])
    }

    pub fn bytes_concat(&self, left: &mut Value, right: &Value) -> Result<Value, HeapError> {
        self.bytes_extend(left, right.as_bytes())
    }

    fn bytes_extend(&self, left: &mut Value, rhs: &[u8]) -> Result<Value, HeapError> {
        if rhs.is_empty() {
            return Ok(std::mem::replace(left, Value::Unit));
        }
        let Value::Ref(ref mut r) = *left else {
            panic!("expected Bytes");
        };
        if r.can_mutate_in_place() {
            let cur_len = match r.obj() {
                HeapObj::Bytes(bytes) => bytes.len(),
                _ => panic!("expected Bytes"),
            };
            let new_len = cur_len
                .checked_add(rhs.len())
                .ok_or(HeapError::OutOfMemory)?;
            r.update_charge(
                OBJECT_OVERHEAD
                    .checked_add(new_len)
                    .ok_or(HeapError::OutOfMemory)?,
            )?;
            if let Some(HeapObj::Bytes(bytes)) = r.get_mut_unique() {
                bytes.extend_from_slice(rhs);
            }
            self.record_reuse_hit();
            return Ok(std::mem::replace(left, Value::Unit));
        }
        self.record_reuse_miss();
        let lhs = left.as_bytes();
        let new_len = lhs
            .len()
            .checked_add(rhs.len())
            .ok_or(HeapError::OutOfMemory)?;
        self.check_alloc_bytes(new_len)?;
        let mut combined = Vec::with_capacity(new_len);
        combined.extend_from_slice(lhs);
        combined.extend_from_slice(rhs);
        let out = self.alloc_bytes(combined)?;
        *left = Value::Unit;
        Ok(out)
    }

    pub fn text_slice(
        &self,
        text: &mut Value,
        start: usize,
        len: usize,
    ) -> Result<Value, HeapError> {
        if start == 0 && len == text.as_text().len() {
            return Ok(std::mem::replace(text, Value::Unit));
        }
        let Value::Ref(ref mut r) = *text else {
            panic!("expected Text");
        };
        if r.can_mutate_in_place() {
            r.update_charge(OBJECT_OVERHEAD + len)?;
            if let Some(HeapObj::Text(s)) = r.get_mut_unique() {
                s.truncate(start + len);
                if start != 0 {
                    s.drain(..start);
                }
                if s.capacity() > 4096 && s.len().saturating_mul(4) < s.capacity() {
                    s.shrink_to_fit();
                }
            }
            self.record_reuse_hit();
            return Ok(std::mem::replace(text, Value::Unit));
        }
        self.record_reuse_miss();
        self.check_alloc_bytes(len)?;
        let sliced = text.as_text()[start..start + len].to_string();
        let out = self.alloc_text(sliced)?;
        *text = Value::Unit;
        Ok(out)
    }

    pub fn text_ascii_case(&self, text: &mut Value, upper: bool) -> Result<Value, HeapError> {
        let Value::Ref(ref mut r) = *text else {
            panic!("expected Text");
        };
        if let Some(HeapObj::Text(s)) = r.get_mut_unique() {
            if upper {
                s.make_ascii_uppercase();
            } else {
                s.make_ascii_lowercase();
            }
            self.record_reuse_hit();
            return Ok(std::mem::replace(text, Value::Unit));
        }
        self.record_reuse_miss();
        self.check_alloc_bytes(text.as_text().len())?;
        let converted = if upper {
            text.as_text().to_ascii_uppercase()
        } else {
            text.as_text().to_ascii_lowercase()
        };
        let out = self.alloc_text(converted)?;
        *text = Value::Unit;
        Ok(out)
    }

    pub fn text_replace_ascii_byte(
        &self,
        text: &mut Value,
        pat: u8,
        rep: u8,
    ) -> Result<Value, HeapError> {
        assert!(
            pat.is_ascii() && rep.is_ascii(),
            "text_replace_ascii_byte requires ASCII bytes"
        );
        if pat == rep || !text.as_text().as_bytes().contains(&pat) {
            return Ok(std::mem::replace(text, Value::Unit));
        }
        let Value::Ref(ref mut r) = *text else {
            panic!("expected Text");
        };
        if let Some(HeapObj::Text(s)) = r.get_mut_unique() {
            let mut bytes = std::mem::take(s).into_bytes();
            for b in &mut bytes {
                if *b == pat {
                    *b = rep;
                }
            }
            *s = String::from_utf8(bytes).expect("ASCII byte replacement preserves UTF-8");
            self.record_reuse_hit();
            return Ok(std::mem::replace(text, Value::Unit));
        }
        self.record_reuse_miss();
        let src = text.as_text().as_bytes();
        self.check_alloc_bytes(src.len())?;
        let mut bytes = Vec::with_capacity(src.len());
        bytes.extend(src.iter().map(|&b| if b == pat { rep } else { b }));
        let replaced = String::from_utf8(bytes).expect("ASCII byte replacement preserves UTF-8");
        let out = self.alloc_text(replaced)?;
        *text = Value::Unit;
        Ok(out)
    }

    fn edit_list(
        &self,
        list: &mut Value,
        edit: impl FnOnce(&mut MoList<Value>) -> Result<(), HeapError>,
    ) -> Result<Value, HeapError> {
        if let Value::Ref(r) = list
            && let Some(HeapObj::List(items)) = r.get_mut_unique()
        {
            edit(items)?;
            self.record_reuse_hit();
            return Ok(std::mem::replace(list, Value::Unit));
        }
        self.record_reuse_miss();
        let mut items = list.as_list().clone();
        edit(&mut items)?;
        let out = self.alloc_list_root(items)?;
        *list = Value::Unit;
        Ok(out)
    }

    fn list_push(&self, list: &mut Value, elem: &mut Value, end: End) -> Result<Value, HeapError> {
        if list.as_list().len() as u64 >= MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        let out = self.edit_list(list, |items| items.push(&self.budget, end, elem.clone()))?;
        *elem = Value::Unit;
        Ok(out)
    }

    pub fn list_append(&self, list: &mut Value, elem: &mut Value) -> Result<Value, HeapError> {
        self.list_push(list, elem, End::Back)
    }

    #[inline]
    pub fn list_append_copy(&self, list: &mut Value, elem: Value) -> Result<Value, HeapError> {
        if list.as_list().len() as u64 >= MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        self.edit_list(list, |items| items.push(&self.budget, End::Back, elem))
    }

    pub fn list_prepend(&self, list: &mut Value, elem: &mut Value) -> Result<Value, HeapError> {
        self.list_push(list, elem, End::Front)
    }

    pub fn list_concat(&self, list: &mut Value, right: &Value) -> Result<Value, HeapError> {
        let right = right.as_list();
        if (list.as_list().len().saturating_add(right.len()) as u64) > MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        self.edit_list(list, |items| {
            *items = items.concat(&self.budget, right)?;
            Ok(())
        })
    }

    pub fn list_slice(
        &self,
        list: &mut Value,
        start: usize,
        count: usize,
    ) -> Result<Value, HeapError> {
        self.edit_list(list, |items| {
            let start = start.min(items.len());
            items.retain_range(&self.budget, start, count.min(items.len() - start))
        })
    }

    pub fn list_reverse(&self, list: &mut Value) -> Result<Value, HeapError> {
        self.edit_list(list, |items| items.reverse(&self.budget))
    }

    pub fn list_set(
        &self,
        list: &mut Value,
        index: usize,
        elem: &mut Value,
    ) -> Result<Value, HeapError> {
        let out = self.edit_list(list, |items| items.set(&self.budget, index, elem.clone()))?;
        *elem = Value::Unit;
        Ok(out)
    }

    pub fn list_remove_at(&self, list: &mut Value, index: usize) -> Result<Value, HeapError> {
        self.edit_list(list, |items| items.remove(&self.budget, index))
    }

    #[inline]
    pub fn map_update_int_unique(
        &self,
        map: &mut Value,
        key: i64,
        default: i64,
        apply: impl FnOnce(i64) -> Option<i64>,
    ) -> Option<Result<bool, Option<HeapError>>> {
        let Value::Ref(reference) = map else {
            return None;
        };
        let Some(HeapObj::Map(entries)) = reference.get_mut_unique() else {
            return None;
        };
        match entries.update_int_unique(self, key, default, apply) {
            Ok(hit) => {
                self.record_reuse_hit();
                Some(Ok(hit))
            }
            Err(err) => Some(Err(err)),
        }
    }

    #[inline]
    pub fn map_set_copy(
        &self,
        types: &TypeTable,
        map: &mut Value,
        key: Value,
        val: Value,
    ) -> Result<Value, HeapError> {
        if let Value::Ref(reference) = map
            && let Some(HeapObj::Map(entries)) = reference.get_mut_unique()
        {
            entries.set(types, self, key, val)?;
            self.record_reuse_hit();
            return Ok(std::mem::replace(map, Value::Unit));
        }
        self.record_reuse_miss();
        let mut copy = map.as_map().clone();
        copy.set(types, self, key, val)?;
        let out = self.alloc_map(copy)?;
        *map = Value::Unit;
        Ok(out)
    }

    pub fn map_set(
        &self,
        types: &TypeTable,
        map: &mut Value,
        key: &mut Value,
        val: &mut Value,
    ) -> Result<Value, HeapError> {
        let out = if let Value::Ref(reference) = map
            && let Some(HeapObj::Map(entries)) = reference.get_mut_unique()
        {
            entries.set(types, self, key.clone(), val.clone())?;
            self.record_reuse_hit();
            std::mem::replace(map, Value::Unit)
        } else {
            self.record_reuse_miss();
            let mut copy = map.as_map().clone();
            copy.set(types, self, key.clone(), val.clone())?;
            let out = self.alloc_map(copy)?;
            *map = Value::Unit;
            out
        };
        *key = Value::Unit;
        *val = Value::Unit;
        Ok(out)
    }

    pub fn map_remove(
        &self,
        types: &TypeTable,
        map: &mut Value,
        key: &Value,
    ) -> Result<Value, HeapError> {
        self.map_take(types, map, key).map(|(_, map)| map)
    }

    pub fn map_take(
        &self,
        types: &TypeTable,
        map: &mut Value,
        key: &Value,
    ) -> Result<(Option<Value>, Value), HeapError> {
        if let Value::Ref(reference) = map
            && let Some(HeapObj::Map(entries)) = reference.get_mut_unique()
        {
            let removed = entries.remove_value(types, self, key)?;
            self.record_reuse_hit();
            return Ok((removed, std::mem::replace(map, Value::Unit)));
        }
        self.record_reuse_miss();
        let mut copy = map.as_map().clone();
        let removed = copy.remove_value(types, self, key)?;
        let out = self.alloc_map(copy)?;
        *map = Value::Unit;
        Ok((removed, out))
    }

    pub fn set_add(
        &self,
        types: &TypeTable,
        set: &mut Value,
        elem: &mut Value,
    ) -> Result<Value, HeapError> {
        let out = if let Value::Ref(reference) = set
            && let Some(HeapObj::Set(entries)) = reference.get_mut_unique()
        {
            entries.add(types, self, elem.clone())?;
            self.record_reuse_hit();
            std::mem::replace(set, Value::Unit)
        } else {
            self.record_reuse_miss();
            let mut copy = set.as_set().clone();
            copy.add(types, self, elem.clone())?;
            let out = self.alloc_set(copy)?;
            *set = Value::Unit;
            out
        };
        *elem = Value::Unit;
        Ok(out)
    }

    #[inline]
    pub fn set_add_int(&self, set: &mut Value, elem: i64) -> Result<Value, HeapError> {
        if let Value::Ref(reference) = set
            && let Some(HeapObj::Set(entries)) = reference.get_mut_unique()
        {
            entries.add_int(self, elem)?;
            self.record_reuse_hit();
            return Ok(std::mem::replace(set, Value::Unit));
        }
        self.record_reuse_miss();
        let mut copy = set.as_set().clone();
        copy.add_int(self, elem)?;
        let out = self.alloc_set(copy)?;
        *set = Value::Unit;
        Ok(out)
    }

    pub fn set_remove(
        &self,
        types: &TypeTable,
        set: &mut Value,
        elem: &Value,
    ) -> Result<Value, HeapError> {
        if let Value::Ref(reference) = set
            && let Some(HeapObj::Set(entries)) = reference.get_mut_unique()
        {
            entries.remove(types, self, elem)?;
            self.record_reuse_hit();
            return Ok(std::mem::replace(set, Value::Unit));
        }
        self.record_reuse_miss();
        let mut copy = set.as_set().clone();
        copy.remove(types, self, elem)?;
        let out = self.alloc_set(copy)?;
        *set = Value::Unit;
        Ok(out)
    }

    pub fn set_union(
        &self,
        types: &TypeTable,
        left: &mut Value,
        right: &Value,
    ) -> Result<Value, HeapError> {
        if let (Value::Ref(lr), Value::Ref(rr)) = (&*left, right)
            && lr.ptr_eq(rr)
        {
            return Ok(std::mem::replace(left, Value::Unit));
        }
        if let Value::Ref(reference) = left
            && let Some(HeapObj::Set(entries)) = reference.get_mut_unique()
        {
            for item in right.as_set().iter() {
                if !entries.contains(types, self.hash_key, item) {
                    entries.add(types, self, item.clone())?;
                }
            }
            self.record_reuse_hit();
            return Ok(std::mem::replace(left, Value::Unit));
        }
        let mut copy = left.as_set().clone();
        for item in right.as_set().iter() {
            if !copy.contains(types, self.hash_key, item) {
                copy.add(types, self, item.clone())?;
            }
        }
        self.record_reuse_miss();
        let out = self.alloc_set(copy)?;
        *left = Value::Unit;
        Ok(out)
    }
}

fn push_if_ref(value: &Value, stack: &mut Vec<HeapRef>) {
    match value {
        Value::Ref(r) | Value::DecimalWide(r) | Value::RangeWide(r) => stack.push(r.clone()),
        Value::ChoiceRef { payload, .. } => stack.push(payload.clone()),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decimal::{DECIMAL_SCALE, decimal_div, decimal_mul};
    use crate::float::format_float;
    use crate::print::{format_decimal, format_duration, format_time};

    #[test]
    fn process_identities_compare_and_hash_across_allocations() {
        let heap = Heap::new(4096);
        for kind in [Capability::ProcessId, Capability::MonitorRef] {
            let types = TypeTable::finish(
                vec![mo_bytecode::TypeDef {
                    kind: mo_bytecode::TypeKind::Capability,
                    parameters: vec![],
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: Some(kind),
                    name_idx: None,
                    name: None,
                    fields: vec![],
                    cases: vec![],
                    is_reference: true,
                    has_fields: false,
                }],
                vec![],
            )
            .unwrap();
            let alloc = |id: u64| heap.alloc_capability(kind, 0, Rc::new(id)).unwrap();
            let (a, b, c) = (alloc(42), alloc(42), alloc(43));
            assert!(crate::equal::value_equal(
                &types,
                heap.hash_key(),
                0,
                &a,
                &b
            ));
            assert!(!crate::equal::value_equal(
                &types,
                heap.hash_key(),
                0,
                &a,
                &c
            ));
            let hash = |v| crate::hash::value_hash(&types, heap.hash_key(), 0, v).unwrap();
            assert_eq!(hash(&a), hash(&b));
            if kind == Capability::ProcessId {
                assert_eq!(crate::print::value_print(&types, 0, &a), "ProcessId(42)");
            }
        }
    }

    #[test]
    fn unique_list_reverse_and_trim_need_no_extra_heap_space() {
        let heap = Heap::new(1024 * 1024);
        let mut list = heap.alloc_list((0..256).map(Value::Int).collect()).unwrap();
        heap.budget().set_limit(heap.budget().used());
        let mut reversed = heap.list_reverse(&mut list).unwrap();
        let trimmed = heap.list_slice(&mut reversed, 45, 123).unwrap();
        assert!(
            trimmed
                .as_list()
                .iter()
                .map(Value::as_int)
                .eq((88..=210).rev())
        );
    }

    #[test]
    fn shared_budget_reclaims_idle_worker_credit_at_exact_limit() {
        const LIMIT: usize = 2 * LOCAL_QUANTUM;
        let shared = HeapBudget::new(LIMIT);
        let ready = std::sync::Barrier::new(2);
        let done = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let heap = Heap::with_budget(shared.clone());
                let held = heap.alloc_bytes(vec![0; 1024 - OBJECT_OVERHEAD]);
                ready.wait();
                done.wait();
                assert!(held.is_ok());
            });
            let heap = Heap::with_budget(shared.clone());
            ready.wait();
            let exact = heap.alloc_bytes(vec![0; LIMIT - 1024 - OBJECT_OVERHEAD]);
            let overflow = heap.alloc_bytes(Vec::new());
            done.wait();
            assert!(exact.is_ok());
            assert_eq!(overflow.err(), Some(HeapError::OutOfMemory));
        });
        assert_eq!(shared.peak(), LIMIT);
        assert_eq!(shared.used(), 0);
    }

    #[test]
    fn shared_list_update_copies_only_a_path_and_oom_preserves_inputs() {
        let heap = Heap::new(4 * 1024 * 1024);
        let initial = heap
            .alloc_list((0..100_000).map(Value::Int).collect())
            .unwrap();
        let mut list = initial.clone();
        let mut replacement = Value::Int(-1);
        let before = heap.budget().used();
        heap.budget().set_limit(before);
        assert_eq!(
            heap.list_set(&mut list, 44_000, &mut replacement).err(),
            Some(HeapError::OutOfMemory)
        );
        assert_eq!(list.as_list()[44_000].as_int(), 44_000);
        assert_eq!(replacement.as_int(), -1);
        assert_eq!(heap.budget().used(), before);
        heap.budget().set_limit(before + 4096);
        let edited = heap.list_set(&mut list, 44_000, &mut replacement).unwrap();
        assert_eq!(edited.as_list()[44_000].as_int(), -1);
        assert_eq!(initial.as_list()[44_000].as_int(), 44_000);
        assert!(heap.budget().used() - before <= 4096);
    }

    #[test]
    fn budget_enforces_limit_and_reclaims_on_drop() {
        let heap = Heap::new(200);
        {
            let _a = heap.alloc_text("hello world".to_string()).unwrap();
            assert!(heap.budget().used() >= 64 + 11);
            assert!(heap.alloc_bytes(vec![0u8; 200]).is_err());
        }
        assert_eq!(heap.budget().used(), 0);
    }

    #[test]
    fn immortal_objects_are_not_mutated_in_place() {
        let heap = Heap::new(1024 * 1024);
        let s = heap.alloc_text("abc".to_string()).unwrap();
        heap.make_immortal(&s);
        assert!(s.as_heap_ref().is_immortal());
        assert!(!s.as_heap_ref().can_mutate_in_place());
        let rhs = heap.alloc_text("def".to_string()).unwrap();
        let mut s_copy = s.clone();
        let combined = heap.text_concat(&mut s_copy, &rhs).unwrap();
        assert!(!s.as_heap_ref().ptr_eq(combined.as_heap_ref()));
        assert_eq!(s.as_text(), "abc");
        assert_eq!(combined.as_text(), "abcdef");
    }

    #[test]
    fn perceus_reset_reuse_and_free_token_unique_vs_shared_and_immortal() {
        use mo_bytecode::{LayoutDef, TypeDef, TypeField, TypeKind};

        let types = TypeTable::finish(
            vec![
                TypeDef {
                    kind: TypeKind::Int,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: false,
                    has_fields: false,
                },
                TypeDef {
                    kind: TypeKind::Record,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: Some("Pair".into()),
                    fields: vec![
                        TypeField {
                            name_idx: None,
                            name: Some("a".into()),
                            ty: 0,
                        },
                        TypeField {
                            name_idx: None,
                            name: Some("b".into()),
                            ty: 0,
                        },
                    ],
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: true,
                },
            ],
            vec![LayoutDef {
                kind: LayoutKind::Record,
                ty: 1,
                case_index: 0,
                function: NO_INDEX,
                fields: vec![0, 0],
            }],
        )
        .unwrap();

        let heap = Heap::new(1024 * 1024);

        let r1 = heap
            .construct(&types, 0, vec![Value::Int(1), Value::Int(2)])
            .unwrap();
        let before_used = heap.budget().used();
        let before_peak = heap.budget().peak();
        assert!(r1.as_heap_ref().can_mutate_in_place());
        let token = heap.reset(r1);
        assert!(token.slot.is_some());
        let slot_ref = token.slot.as_ref().unwrap().clone();
        let slot_ptr_snapshot = format!("{:p}", slot_ref.obj());
        drop(slot_ref);
        let r2 = heap
            .reuse_owned(&types, token, 0, vec![Value::Int(10), Value::Int(20)])
            .unwrap();
        assert_eq!(format!("{:p}", r2.as_heap_ref().obj()), slot_ptr_snapshot);
        assert_eq!(heap.budget().used(), before_used);
        assert_eq!(heap.budget().peak(), before_peak);
        assert_eq!(heap.extract_field(&r2, 0).as_int(), 10);
        assert_eq!(heap.extract_field(&r2, 1).as_int(), 20);

        let tok_free = heap.reset(r2);
        assert!(tok_free.slot.is_some());
        heap.free_token(tok_free);
        assert_eq!(heap.budget().used(), 0);

        let shared = heap
            .construct(&types, 0, vec![Value::Int(3), Value::Int(4)])
            .unwrap();
        let keeper = shared.clone();
        assert!(!shared.as_heap_ref().can_mutate_in_place());
        let tok_shared = heap.reset(shared);
        assert!(tok_shared.slot.is_none());
        let rebuilt = heap
            .reuse_owned(&types, tok_shared, 0, vec![Value::Int(30), Value::Int(40)])
            .unwrap();
        assert!(!keeper.as_heap_ref().ptr_eq(rebuilt.as_heap_ref()));
        assert_eq!(heap.extract_field(&keeper, 0).as_int(), 3);
        assert_eq!(heap.extract_field(&keeper, 1).as_int(), 4);
        assert_eq!(heap.extract_field(&rebuilt, 0).as_int(), 30);
        assert_eq!(heap.extract_field(&rebuilt, 1).as_int(), 40);

        let imm = heap
            .construct(&types, 0, vec![Value::Int(5), Value::Int(6)])
            .unwrap();
        heap.make_immortal(&imm);
        let tok_imm = heap.reset(imm.clone());
        assert!(tok_imm.slot.is_none());
        let from_imm = heap
            .reuse_owned(&types, tok_imm, 0, vec![Value::Int(50), Value::Int(60)])
            .unwrap();
        assert!(!imm.as_heap_ref().ptr_eq(from_imm.as_heap_ref()));
        assert_eq!(heap.extract_field(&imm, 0).as_int(), 5);
        assert_eq!(heap.extract_field(&from_imm, 0).as_int(), 50);
    }

    #[test]
    fn perceus_set_field_and_collections_unique_inplace_vs_shared_cow() {
        use mo_bytecode::{LayoutDef, TypeDef, TypeField, TypeKind};

        let types = TypeTable::finish(
            vec![
                TypeDef {
                    kind: TypeKind::Int,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: false,
                    has_fields: false,
                },
                TypeDef {
                    kind: TypeKind::Record,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: Some("Box".into()),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("v".into()),
                        ty: 0,
                    }],
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: true,
                },
            ],
            vec![LayoutDef {
                kind: LayoutKind::Record,
                ty: 1,
                case_index: 0,
                function: NO_INDEX,
                fields: vec![0],
            }],
        )
        .unwrap();

        let heap = Heap::new_with_hash_key(1024 * 1024, [0, 0]);

        let rec = heap.construct(&types, 0, vec![Value::Int(1)]).unwrap();
        let rec_addr = format!("{:p}", rec.as_heap_ref().obj());
        rec.as_heap_ref().set_cached_hash(Some(0x1234));
        let rec2 = heap.set_field_owned(rec, 0, Value::Int(9)).unwrap();
        assert_eq!(format!("{:p}", rec2.as_heap_ref().obj()), rec_addr);
        assert_eq!(rec2.as_heap_ref().cached_hash(), None);
        assert_eq!(heap.extract_field(&rec2, 0).as_int(), 9);

        let rec_keep = rec2.clone();
        let rec3 = heap.set_field_owned(rec2, 0, Value::Int(99)).unwrap();
        assert!(!rec_keep.as_heap_ref().ptr_eq(rec3.as_heap_ref()));
        assert_eq!(heap.extract_field(&rec_keep, 0).as_int(), 9);
        assert_eq!(heap.extract_field(&rec3, 0).as_int(), 99);

        let mut list = heap
            .alloc_list(VecDeque::from([Value::Int(1), Value::Int(2)]))
            .unwrap();
        let list_addr = format!("{:p}", list.as_heap_ref().obj());
        let mut elem = Value::Int(3);
        list = heap.list_append(&mut list, &mut elem).unwrap();
        assert_eq!(format!("{:p}", list.as_heap_ref().obj()), list_addr);
        let mut head = Value::Int(0);
        list = heap.list_prepend(&mut list, &mut head).unwrap();
        assert_eq!(format!("{:p}", list.as_heap_ref().obj()), list_addr);
        let mut repl = Value::Int(20);
        list = heap.list_set(&mut list, 2, &mut repl).unwrap();
        assert_eq!(format!("{:p}", list.as_heap_ref().obj()), list_addr);
        list = heap.list_reverse(&mut list).unwrap();
        assert_eq!(format!("{:p}", list.as_heap_ref().obj()), list_addr);
        list = heap.list_remove_at(&mut list, 0).unwrap();
        assert_eq!(format!("{:p}", list.as_heap_ref().obj()), list_addr);
        list = heap.list_slice(&mut list, 0, 2).unwrap();
        assert_eq!(format!("{:p}", list.as_heap_ref().obj()), list_addr);
        let vals: Vec<i64> = list.as_list().iter().map(Value::as_int).collect();
        assert_eq!(vals, vec![20, 1]);

        let list_keep = list.clone();
        let mut extra = Value::Int(77);
        let list_cow = heap.list_append(&mut list, &mut extra).unwrap();
        assert!(!list_keep.as_heap_ref().ptr_eq(list_cow.as_heap_ref()));
        assert_eq!(list_keep.as_list().len(), 2);
        assert_eq!(list_cow.as_list().len(), 3);

        let mut map = heap.alloc_map(MoMap::new(0, 0)).unwrap();
        let map_addr = format!("{:p}", map.as_heap_ref().obj());
        let base_used = heap.budget().used();
        let entry_bytes = size_of::<Option<(u64, Value, Value)>>();
        let first_entry_charge = 2 * OBJECT_OVERHEAD + entry_bytes + size_of::<usize>();
        let mut k1 = Value::Int(1);
        let mut v1 = Value::Int(10);
        map = heap.map_set(&types, &mut map, &mut k1, &mut v1).unwrap();
        assert_eq!(format!("{:p}", map.as_heap_ref().obj()), map_addr);
        assert_eq!(heap.budget().used(), base_used + first_entry_charge);
        let mut k1b = Value::Int(1);
        let mut v1b = Value::Int(11);
        map = heap.map_set(&types, &mut map, &mut k1b, &mut v1b).unwrap();
        assert_eq!(format!("{:p}", map.as_heap_ref().obj()), map_addr);
        assert_eq!(heap.budget().used(), base_used + first_entry_charge);
        map = heap.map_remove(&types, &mut map, &Value::Int(1)).unwrap();
        assert_eq!(format!("{:p}", map.as_heap_ref().obj()), map_addr);
        assert_eq!(heap.budget().used(), base_used);

        let map_keep = map.clone();
        let mut k2 = Value::Int(2);
        let mut v2 = Value::Int(20);
        let map_cow = heap.map_set(&types, &mut map, &mut k2, &mut v2).unwrap();
        assert!(!map_keep.as_heap_ref().ptr_eq(map_cow.as_heap_ref()));
        assert_eq!(map_keep.as_map().len(), 0);
        assert_eq!(map_cow.as_map().len(), 1);

        let mut set = heap.alloc_set(MoSet::new(0)).unwrap();
        let set_addr = format!("{:p}", set.as_heap_ref().obj());
        let set_base = heap.budget().used();
        let mut s1 = Value::Int(4);
        set = heap.set_add(&types, &mut set, &mut s1).unwrap();
        assert_eq!(format!("{:p}", set.as_heap_ref().obj()), set_addr);
        assert_eq!(heap.budget().used(), set_base + first_entry_charge);
        let rhs_set = heap
            .alloc_set({
                let mut m = MoSet::new(0);
                m.add(&types, &heap, Value::Int(4)).unwrap();
                m.add(&types, &heap, Value::Int(5)).unwrap();
                m
            })
            .unwrap();
        let used_with_rhs = heap.budget().used();
        set = heap.set_union(&types, &mut set, &rhs_set).unwrap();
        assert_eq!(format!("{:p}", set.as_heap_ref().obj()), set_addr);
        assert_eq!(set.as_set().len(), 2);
        let hash = |n| crate::hash::value_hash(&types, heap.hash_key(), 0, &Value::Int(n)).unwrap();
        let branches = 1 + (hash(4) ^ hash(5)).trailing_zeros() as usize / 5;
        let new_nodes = OBJECT_OVERHEAD
            + size_of::<usize>()
            + branches * (OBJECT_OVERHEAD + size_of::<usize>())
            + size_of::<usize>();
        assert_eq!(
            heap.budget().used(),
            used_with_rhs + entry_bytes + new_nodes
        );
        set = heap.set_remove(&types, &mut set, &Value::Int(4)).unwrap();
        assert_eq!(format!("{:p}", set.as_heap_ref().obj()), set_addr);
        assert_eq!(set.as_set().len(), 1);

        let set_keep = set.clone();
        let mut s9 = Value::Int(9);
        let set_cow = heap.set_add(&types, &mut set, &mut s9).unwrap();
        assert!(!set_keep.as_heap_ref().ptr_eq(set_cow.as_heap_ref()));
        assert_eq!(set_keep.as_set().len(), 1);
        assert_eq!(set_cow.as_set().len(), 2);

        let mut txt = heap.alloc_text("  HeLLo ".into()).unwrap();
        let txt_addr = format!("{:p}", txt.as_heap_ref().obj());
        let rhs = heap.alloc_text("Mo  ".into()).unwrap();
        txt = heap.text_concat(&mut txt, &rhs).unwrap();
        assert_eq!(format!("{:p}", txt.as_heap_ref().obj()), txt_addr);
        txt = heap.text_slice(&mut txt, 2, 8).unwrap();
        assert_eq!(format!("{:p}", txt.as_heap_ref().obj()), txt_addr);
        txt = heap.text_ascii_case(&mut txt, false).unwrap();
        assert_eq!(format!("{:p}", txt.as_heap_ref().obj()), txt_addr);
        assert_eq!(txt.as_text(), "hello mo");

        let tight = Heap::new(OBJECT_OVERHEAD + 6);
        let mut a = tight.alloc_text("hello".into()).unwrap();
        let b = heap.alloc_text(" world!".into()).unwrap();
        assert_eq!(
            tight.text_concat(&mut a, &b).err(),
            Some(HeapError::OutOfMemory)
        );
        assert_eq!(a.as_text(), "hello");
    }

    #[test]
    fn float_formatting_matches_spec() {
        let cases = [
            (0.0, "0"),
            (-0.0, "-0"),
            (f64::NAN, "nan"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (1.5, "1.5"),
            (0.1, "0.1"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1e-5, "0.00001"),
            (1e20, "100000000000000000000"),
            (1e21, "1e21"),
        ];
        for (val, expected) in cases {
            let mut out = String::new();
            format_float(val, &mut out);
            assert_eq!(out, expected, "for {val:?}");
        }
    }

    #[test]
    fn decimal_mul_div_ties_to_even() {
        let half = DECIMAL_SCALE / 2;
        let one_and_half = DECIMAL_SCALE + half;
        let prod = decimal_mul(half, one_and_half).unwrap();
        let mut s = String::new();
        format_decimal(&mut s, prod);
        assert_eq!(s, "0.75");

        let one = DECIMAL_SCALE;
        let three = 3 * DECIMAL_SCALE;
        let third = decimal_div(one, three).unwrap();
        let mut s2 = String::new();
        format_decimal(&mut s2, third);
        assert_eq!(s2, "0.333333333333333333");
    }

    #[test]
    fn time_and_duration_formatting() {
        let mut t = String::new();
        format_time(&mut t, 0);
        assert_eq!(t, "1970-01-01T00:00:00Z");

        let mut d = String::new();
        format_duration(&mut d, 1_500_000);
        assert_eq!(d, "1.5s");
    }

    #[test]
    fn lock_free_heap_budget_concurrent_threads_and_random_hash_key() {
        let heap = Heap::new(10_000);
        assert_ne!(heap.hash_key(), DEFAULT_HASH_KEY);

        let budget = HeapBudget::new(50_000);
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let b = budget.clone();
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        b.charge(16).expect("within limit");
                        b.release(16);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("worker join");
        }
        assert_eq!(budget.used(), 0);
        assert!(budget.peak() >= 16);
        assert_eq!(budget.charge(50_001), Err(HeapError::OutOfMemory));
        assert_eq!(budget.used(), 0);

        let mut scratch = ScratchGuard::new(&budget);
        scratch.charge(200).expect("scratch charge");
        assert_eq!(budget.used(), 200);
        assert_eq!(budget.scratch_used(), 200);
        assert_eq!(budget.scratch_peak(), 200);
        drop(scratch);
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.scratch_used(), 0);
        assert_eq!(budget.scratch_peak(), 200);
    }

    #[test]
    fn heap_alloc_and_reuse_counters_cover_collections_text_bytes_and_charged_bytes() {
        let mk = |kind: mo_bytecode::TypeKind, parameters: Vec<u32>| mo_bytecode::TypeDef {
            kind,
            parameters,
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: None,
            fields: vec![],
            cases: vec![],
            is_reference: matches!(
                kind,
                mo_bytecode::TypeKind::Text
                    | mo_bytecode::TypeKind::Map
                    | mo_bytecode::TypeKind::Set
            ),
            has_fields: false,
        };
        let text_ty = 0u32;
        let int_ty = 1u32;
        let map_ty = 2u32;
        let set_ty = 3u32;
        let float_ty = 4u32;
        let types = TypeTable::finish(
            vec![
                mk(mo_bytecode::TypeKind::Text, vec![]),
                mk(mo_bytecode::TypeKind::Int, vec![]),
                mk(mo_bytecode::TypeKind::Map, vec![text_ty, int_ty]),
                mk(mo_bytecode::TypeKind::Set, vec![int_ty]),
                mk(mo_bytecode::TypeKind::Float, vec![]),
            ],
            vec![],
        )
        .unwrap();

        let heap = Heap::new(1024 * 1024);
        assert_eq!(heap.alloc_count(), 0);
        assert_eq!(heap.reuse_hits(), 0);
        assert_eq!(heap.reuse_misses(), 0);

        let mut list = heap.alloc_list(VecDeque::new()).unwrap();
        let allocs_after_empty = heap.alloc_count();
        assert_eq!(allocs_after_empty, 1);
        for i in 0..80i64 {
            let mut elem = Value::Int(i);
            list = heap.list_append(&mut list, &mut elem).unwrap();
        }
        assert!(heap.reuse_hits() >= 80);
        assert_eq!(heap.reuse_misses(), 0);
        assert!(heap.alloc_count() > allocs_after_empty + 1);

        let shared_list = list.clone();
        let mut extra = Value::Int(999);
        let _ = heap.list_append(&mut list, &mut extra).unwrap();
        drop(shared_list);
        assert_eq!(heap.reuse_misses(), 1);

        let mut text = heap.alloc_text("abc".to_string()).unwrap();
        let suffix = heap.alloc_text("def".to_string()).unwrap();
        let hits_before = heap.reuse_hits();
        text = heap.text_concat(&mut text, &suffix).unwrap();
        assert_eq!(heap.reuse_hits(), hits_before + 1);
        let shared_text = text.clone();
        let _ = heap.text_ascii_case(&mut text, true).unwrap();
        drop(shared_text);
        assert_eq!(heap.reuse_misses(), 2);

        let mut bytes = heap.alloc_bytes(vec![1, 2]).unwrap();
        let hits_before = heap.reuse_hits();
        let bytes = heap.bytes_push(&mut bytes, 3).unwrap();
        assert_eq!(bytes.as_bytes(), &[1, 2, 3]);
        assert_eq!(heap.reuse_hits(), hits_before + 1);

        let mut cb = ChargedBytes::new(heap.budget().clone());
        cb.extend(b"hello").unwrap();
        let allocs_before_cb = heap.alloc_count();
        let _ = cb.into_value().unwrap();
        assert_eq!(heap.alloc_count(), allocs_before_cb + 1);

        let mut map = heap.alloc_map(MoMap::new(text_ty, int_ty)).unwrap();
        let allocs_before_map = heap.alloc_count();
        let hits_before_map = heap.reuse_hits();
        let mut k1 = heap.alloc_text("a".to_string()).unwrap();
        let mut v1 = Value::Int(1);
        map = heap.map_set(&types, &mut map, &mut k1, &mut v1).unwrap();
        let mut k2 = heap.alloc_text("b".to_string()).unwrap();
        let mut v2 = Value::Int(2);
        map = heap.map_set(&types, &mut map, &mut k2, &mut v2).unwrap();
        assert_eq!(heap.reuse_hits(), hits_before_map + 2);
        assert!(heap.alloc_count() > allocs_before_map);

        let mut map_rev = heap.alloc_map(MoMap::new(text_ty, int_ty)).unwrap();
        let mut rk2 = heap.alloc_text("b".to_string()).unwrap();
        let mut rv2 = Value::Int(2);
        map_rev = heap
            .map_set(&types, &mut map_rev, &mut rk2, &mut rv2)
            .unwrap();
        let mut rk1 = heap.alloc_text("a".to_string()).unwrap();
        let mut rv1 = Value::Int(1);
        map_rev = heap
            .map_set(&types, &mut map_rev, &mut rk1, &mut rv1)
            .unwrap();

        let enc_a = saved::encode_canonical_value(&types, map_ty, &map, false).unwrap();
        let enc_b = saved::encode_canonical_value(&types, map_ty, &map_rev, false).unwrap();
        assert_eq!(enc_a.bytes, enc_b.bytes);
        assert!(!enc_a.has_nan);

        let mut set1 = heap.alloc_set(MoSet::new(int_ty)).unwrap();
        let mut s1 = Value::Int(10);
        let mut s2 = Value::Int(20);
        set1 = heap.set_add(&types, &mut set1, &mut s1).unwrap();
        set1 = heap.set_add(&types, &mut set1, &mut s2).unwrap();
        let mut set2 = heap.alloc_set(MoSet::new(int_ty)).unwrap();
        let mut s3 = Value::Int(20);
        let mut s4 = Value::Int(10);
        set2 = heap.set_add(&types, &mut set2, &mut s3).unwrap();
        set2 = heap.set_add(&types, &mut set2, &mut s4).unwrap();
        assert_eq!(
            saved::encode_canonical_value(&types, set_ty, &set1, false)
                .unwrap()
                .bytes,
            saved::encode_canonical_value(&types, set_ty, &set2, false)
                .unwrap()
                .bytes
        );

        let pos_zero =
            saved::encode_canonical_value(&types, float_ty, &Value::Float(0.0), false).unwrap();
        let neg_zero =
            saved::encode_canonical_value(&types, float_ty, &Value::Float(-0.0), false).unwrap();
        assert_eq!(pos_zero.bytes, neg_zero.bytes);
        let nan_enc =
            saved::encode_canonical_value(&types, float_ty, &Value::Float(f64::NAN), false)
                .unwrap();
        assert!(nan_enc.has_nan);
    }

    #[test]
    fn heap_budget_reference_is_race_free_across_threads() {
        let heap = Heap::new(64 * 1024 * 1024);
        let budget = heap.budget();
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..5_000 {
                    budget.charge(64).unwrap();
                    budget.release(64);
                }
            });
            for _ in 0..5_000 {
                let v = heap.alloc_text("abc".to_string()).unwrap();
                drop(v);
            }
        });
        assert_eq!(heap.budget().used(), 0);
    }

    #[test]
    fn text_slice_shrinks_excess_capacity_and_set_union_reuses_unique_left_in_place() {
        let heap = Heap::new(2 * 1024 * 1024);
        let mut big = heap.alloc_text("x".repeat(65_536)).unwrap();
        let sliced = heap.text_slice(&mut big, 0, 1).unwrap();
        assert_eq!(sliced.as_text(), "x");
        if let Value::Ref(r) = &sliced
            && let HeapObj::Text(s) = r.obj()
        {
            assert!(s.capacity() <= 4096);
        }

        let types = TypeTable::finish(
            vec![mo_bytecode::TypeDef {
                kind: mo_bytecode::TypeKind::Int,
                parameters: Vec::new(),
                result: NO_INDEX,
                function: NO_INDEX,
                capability: None,
                name_idx: None,
                name: None,
                fields: Vec::new(),
                cases: Vec::new(),
                is_reference: false,
                has_fields: false,
            }],
            Vec::new(),
        )
        .unwrap();
        let mut left = heap.alloc_set(MoSet::new(0)).unwrap();
        for i in 0..64 {
            let mut v = Value::Int(i);
            left = heap.set_add(&types, &mut left, &mut v).unwrap();
        }
        let mut right = heap.alloc_set(MoSet::new(0)).unwrap();
        let mut v64 = Value::Int(64);
        right = heap.set_add(&types, &mut right, &mut v64).unwrap();
        let used_before = heap.budget().used();
        let peak_before = heap.budget().peak();
        let merged = heap.set_union(&types, &mut left, &right).unwrap();
        assert_eq!(merged.as_set().len(), 65);
        assert!(heap.budget().peak() - used_before.max(peak_before) < 1024);
    }

    #[test]
    fn equal_and_compare_are_iterative_for_deep_lists_maps_and_sets() {
        let heap = Heap::new(64 * 1024 * 1024);
        let types = TypeTable::finish(
            vec![
                mo_bytecode::TypeDef {
                    kind: mo_bytecode::TypeKind::Int,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: false,
                    has_fields: false,
                },
                mo_bytecode::TypeDef {
                    kind: mo_bytecode::TypeKind::List,
                    parameters: vec![1],
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: false,
                },
                mo_bytecode::TypeDef {
                    kind: mo_bytecode::TypeKind::Set,
                    parameters: vec![2],
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: false,
                },
            ],
            Vec::new(),
        )
        .unwrap();

        let empty = heap.alloc_list(VecDeque::new()).unwrap();
        let mut a = empty.clone();
        let mut b = empty.clone();
        for _ in 0..4_000 {
            a = heap.alloc_list_from_vec(vec![a]).unwrap();
            b = heap.alloc_list_from_vec(vec![b, empty.clone()]).unwrap();
        }
        assert_eq!(
            crate::equal::value_compare(&types, heap.hash_key(), 1, &a, &b),
            Some(std::cmp::Ordering::Less)
        );

        let mut sa = heap.alloc_set(MoSet::new(2)).unwrap();
        let mut sb = heap.alloc_set(MoSet::new(2)).unwrap();
        for _ in 0..2_000 {
            let mut next_a = heap.alloc_set(MoSet::new(2)).unwrap();
            let mut next_b = heap.alloc_set(MoSet::new(2)).unwrap();
            next_a = heap.set_add(&types, &mut next_a, &mut sa).unwrap();
            next_b = heap.set_add(&types, &mut next_b, &mut sb).unwrap();
            sa = next_a;
            sb = next_b;
        }
        assert!(crate::equal::value_equal(
            &types,
            heap.hash_key(),
            2,
            &sa,
            &sb
        ));
    }

    #[test]
    fn hierarchical_budget_enforces_child_and_parent_caps_and_reclaims_quanta() {
        let root = HeapBudget::new(128 * 1024);
        let c1_budget = root.child(96 * 1024);
        let c2_budget = root.child(96 * 1024);
        assert_eq!(c1_budget.limit(), 96 * 1024);
        assert_eq!(root.child(256 * 1024).limit(), 128 * 1024);

        let h1 = Heap::with_budget(c1_budget.clone());
        let h2 = Heap::with_budget(c2_budget.clone());

        assert!(matches!(
            h1.alloc_bytes(vec![1u8; 100 * 1024]),
            Err(HeapError::OutOfMemory)
        ));

        let b1 = h1.alloc_bytes(vec![1u8; 72 * 1024]).unwrap();
        assert!(c1_budget.used() >= 72 * 1024);
        assert_eq!(root.used(), c1_budget.used());

        let b2 = h2.alloc_bytes(vec![2u8; 50 * 1024]).unwrap();
        assert_eq!(root.used(), c1_budget.used() + c2_budget.used());
        assert!(root.used() <= root.limit());

        assert!(matches!(
            h2.alloc_bytes(vec![3u8; 16 * 1024]),
            Err(HeapError::OutOfMemory)
        ));

        drop(b1);
        let b3 = h2.alloc_bytes(vec![4u8; 40 * 1024]).unwrap();
        drop(b2);
        drop(b3);
        drop(h1);
        drop(h2);
        assert_eq!(root.used(), 0);
        assert_eq!(c1_budget.used(), 0);
        assert_eq!(c2_budget.used(), 0);

        let lease = BudgetLease::acquire(&root, 80 * 1024).unwrap();
        assert_eq!(root.used(), 80 * 1024);
        assert!(matches!(lease.try_clone(), Err(HeapError::OutOfMemory)));
        let charged = ChargedBytes::from_vec(root.clone(), vec![7u8; 40 * 1024]).unwrap();
        assert!(matches!(charged.try_clone(), Err(HeapError::OutOfMemory)));
        drop(charged);
        drop(lease);
        assert_eq!(root.used(), 0);

        let shared_root = HeapBudget::new(256 * 1024);
        let mut handles = Vec::new();
        for _ in 0..4 {
            let child = shared_root.child(192 * 1024);
            handles.push(std::thread::spawn(move || {
                let heap = Heap::with_budget(child);
                let mut held = Vec::new();
                for _ in 0..64 {
                    if let Ok(v) = heap.alloc_bytes(vec![9u8; 4096]) {
                        held.push(v);
                    } else {
                        held.clear();
                    }
                }
                drop(held);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(shared_root.peak() <= shared_root.limit());
        assert_eq!(shared_root.used(), 0);
    }
}
