use std::cell::Cell;

use mo_bytecode::types::TypeTable;
use mo_def::limits::MO_LIMIT_COLLECTION_SIZE;

use crate::equal::value_equal;
use crate::hamt::{Hamt, HamtHit};
use crate::hash::{mix, value_hash};
use crate::rrb::{End, MoList};
use crate::{Heap, HeapError, Value};

type Entry = (u64, Value, Value);

#[derive(Clone)]
pub struct MoMap {
    pub key_type: u32,
    pub val_type: u32,
    entries: MoList<Option<Entry>>,
    index: Hamt,
    active: usize,
    last_key: Cell<i64>,
    last_slot: Cell<usize>,
}

impl MoMap {
    pub fn new(key_type: u32, val_type: u32) -> Self {
        Self {
            key_type,
            val_type,
            entries: MoList::default(),
            index: Hamt::default(),
            active: 0,
            last_key: Cell::new(0),
            last_slot: Cell::new(usize::MAX),
        }
    }

    pub fn len(&self) -> usize {
        self.active
    }

    pub fn is_empty(&self) -> bool {
        self.active == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.entries
            .iter()
            .filter_map(|e| e.as_ref().map(|(_, k, v)| (k, v)))
    }

    pub fn next_entry(&self, from: usize) -> Option<usize> {
        self.entries.find_from(from, Option::is_some)
    }

    pub fn entry_at(&self, slot: usize) -> Option<(&Value, &Value)> {
        self.entries
            .get(slot)?
            .as_ref()
            .map(|(_, key, value)| (key, value))
    }

    pub(crate) fn slots_for_hash(&self, hash: u64) -> HamtHit<'_> {
        self.index.get_hit(hash)
    }

    #[inline]
    fn find_entry_val(
        &self,
        types: &TypeTable,
        hash_key: [u64; 2],
        hash: u64,
        key: &Value,
    ) -> Option<(usize, &Value)> {
        match self.index.get_hit(hash) {
            HamtHit::Empty => None,
            HamtHit::One(slot) => {
                let (stored, val) = self.entry_at(slot)?;
                let matched = match (stored, key) {
                    (Value::Int(s), Value::Int(n)) => *s == *n,
                    _ => value_equal(types, hash_key, self.key_type, stored, key),
                };
                matched.then_some((slot, val))
            }
            HamtHit::Many(slots) => {
                if let Value::Int(needle) = key {
                    for &slot in slots {
                        if let Some((Value::Int(stored), val)) = self.entry_at(slot)
                            && *stored == *needle
                        {
                            return Some((slot, val));
                        }
                    }
                    return None;
                }
                for &slot in slots {
                    if let Some((stored, val)) = self.entry_at(slot)
                        && value_equal(types, hash_key, self.key_type, stored, key)
                    {
                        return Some((slot, val));
                    }
                }
                None
            }
        }
    }

    #[inline]
    fn find_entry(
        &self,
        types: &TypeTable,
        hash_key: [u64; 2],
        hash: u64,
        key: &Value,
    ) -> Option<usize> {
        self.find_entry_val(types, hash_key, hash, key)
            .map(|(slot, _)| slot)
    }

    #[inline]
    pub fn get(&self, types: &TypeTable, hash_key: [u64; 2], key: &Value) -> Option<&Value> {
        if self.is_empty() {
            return None;
        }
        if let Value::Int(needle) = *key {
            let hint = self.last_slot.get();
            if hint != usize::MAX
                && self.last_key.get() == needle
                && let Some(Some((_, Value::Int(stored), val))) = self.entries.get(hint)
                && *stored == needle
            {
                return Some(val);
            }
            let hash = mix(hash_key, u64::from(self.key_type), needle as u64);
            let (slot, val) = self.find_entry_val(types, hash_key, hash, key)?;
            self.last_key.set(needle);
            self.last_slot.set(slot);
            return Some(val);
        }
        let hash = value_hash(types, hash_key, self.key_type, key)?;
        let (_, val) = self.find_entry_val(types, hash_key, hash, key)?;
        Some(val)
    }

    pub fn contains_key(&self, types: &TypeTable, hash_key: [u64; 2], key: &Value) -> bool {
        self.get(types, hash_key, key).is_some()
    }

    fn insert_entry(
        &mut self,
        heap: &Heap,
        hash: u64,
        key: Value,
        val: Value,
    ) -> Result<(), HeapError> {
        let budget = &heap.budget;
        let slot = self.entries.len();
        self.index.insert(budget, hash, slot, || {
            self.entries.push(budget, End::Back, Some((hash, key, val)))
        })?;
        self.active += 1;
        Ok(())
    }

    #[inline]
    pub fn update_int_unique(
        &mut self,
        heap: &Heap,
        needle: i64,
        default: i64,
        apply: impl FnOnce(i64) -> Option<i64>,
    ) -> Result<bool, Option<HeapError>> {
        let hash_key = heap.hash_key();
        let hash = mix(hash_key, u64::from(self.key_type), needle as u64);
        match self.index.get_hit(hash) {
            HamtHit::One(slot) => {
                if let Some(Some((_, Value::Int(stored), current))) =
                    self.entries.get_mut_unique(slot)
                {
                    if *stored == needle {
                        let cur = current.as_int();
                        let next = apply(cur).ok_or(None)?;
                        *current = Value::Int(next);
                        return Ok(true);
                    }
                } else if let Some((Value::Int(stored), current)) = self.entry_at(slot)
                    && *stored == needle
                {
                    let cur = current.as_int();
                    let next = apply(cur).ok_or(None)?;
                    self.entries
                        .set(
                            &heap.budget,
                            slot,
                            Some((hash, Value::Int(needle), Value::Int(next))),
                        )
                        .map_err(Some)?;
                    return Ok(true);
                }
            }
            HamtHit::Many(slots) => {
                let mut found_slot = None;
                for &slot in slots {
                    if let Some((Value::Int(stored), _)) = self.entry_at(slot)
                        && *stored == needle
                    {
                        found_slot = Some(slot);
                        break;
                    }
                }
                if let Some(slot) = found_slot {
                    if let Some(Some((_, _, current))) = self.entries.get_mut_unique(slot) {
                        let cur = current.as_int();
                        let next = apply(cur).ok_or(None)?;
                        *current = Value::Int(next);
                        return Ok(true);
                    }
                    let Some((_, current)) = self.entry_at(slot) else {
                        return Err(None);
                    };
                    let cur = current.as_int();
                    let next = apply(cur).ok_or(None)?;
                    self.entries
                        .set(
                            &heap.budget,
                            slot,
                            Some((hash, Value::Int(needle), Value::Int(next))),
                        )
                        .map_err(Some)?;
                    return Ok(true);
                }
            }
            HamtHit::Empty => {}
        }
        if self.active as u64 >= MO_LIMIT_COLLECTION_SIZE {
            return Err(Some(HeapError::OutOfMemory));
        }
        let next = apply(default).ok_or(None)?;
        self.insert_entry(heap, hash, Value::Int(needle), Value::Int(next))
            .map_err(Some)?;
        Ok(false)
    }

    #[expect(
        clippy::expect_used,
        reason = "verified bytecode guarantees Map keys implement Hash and indexed slots have entries"
    )]
    #[inline]
    pub fn set(
        &mut self,
        types: &TypeTable,
        heap: &Heap,
        key: Value,
        val: Value,
    ) -> Result<(), HeapError> {
        let hint = self.last_slot.get();
        if let Value::Int(needle) = key {
            if hint < self.entries.len() && self.last_key.get() == needle {
                if let Some(Some((_, Value::Int(stored), current))) =
                    self.entries.get_mut_unique(hint)
                    && *stored == needle
                {
                    if matches!((&*current, &val), (Value::Unit, Value::Unit)) {
                        return Ok(());
                    }
                    *current = val;
                    return Ok(());
                }
                if let Some(Some((stored_hash, Value::Int(stored), current))) =
                    self.entries.get(hint)
                    && *stored == needle
                {
                    if matches!((current, &val), (Value::Unit, Value::Unit)) {
                        return Ok(());
                    }
                    let h = *stored_hash;
                    return self.entries.set(
                        &heap.budget,
                        hint,
                        Some((h, Value::Int(needle), val)),
                    );
                }
            }
            let hash_key = heap.hash_key();
            let hash = mix(hash_key, u64::from(self.key_type), needle as u64);
            match self.index.get_hit(hash) {
                HamtHit::One(slot) => {
                    if let Some(Some((_, Value::Int(stored), current))) =
                        self.entries.get_mut_unique(slot)
                    {
                        if *stored == needle {
                            self.last_key.set(needle);
                            self.last_slot.set(slot);
                            if !matches!((&*current, &val), (Value::Unit, Value::Unit)) {
                                *current = val;
                            }
                            return Ok(());
                        }
                    } else if let Some((Value::Int(stored), current)) = self.entry_at(slot)
                        && *stored == needle
                    {
                        self.last_key.set(needle);
                        self.last_slot.set(slot);
                        if matches!((current, &val), (Value::Unit, Value::Unit)) {
                            return Ok(());
                        }
                        return self.entries.set(
                            &heap.budget,
                            slot,
                            Some((hash, Value::Int(needle), val)),
                        );
                    }
                }
                HamtHit::Many(slots) => {
                    let mut found_slot = None;
                    for &slot in slots {
                        if let Some((Value::Int(stored), _)) = self.entry_at(slot)
                            && *stored == needle
                        {
                            found_slot = Some(slot);
                            break;
                        }
                    }
                    if let Some(slot) = found_slot {
                        self.last_key.set(needle);
                        self.last_slot.set(slot);
                        if let Some(Some((_, _, current))) = self.entries.get_mut_unique(slot) {
                            if !matches!((&*current, &val), (Value::Unit, Value::Unit)) {
                                *current = val;
                            }
                            return Ok(());
                        }
                        let (_, current) = self.entry_at(slot).expect("live slot");
                        if matches!((current, &val), (Value::Unit, Value::Unit)) {
                            return Ok(());
                        }
                        return self.entries.set(
                            &heap.budget,
                            slot,
                            Some((hash, Value::Int(needle), val)),
                        );
                    }
                }
                HamtHit::Empty => {}
            }
            if self.active as u64 == MO_LIMIT_COLLECTION_SIZE {
                return Err(HeapError::OutOfMemory);
            }
            let slot = self.entries.len();
            self.insert_entry(heap, hash, key, val)?;
            self.last_key.set(needle);
            self.last_slot.set(slot);
            return Ok(());
        }
        let hash_key = heap.hash_key();
        let hash = value_hash(types, hash_key, self.key_type, &key).expect("hashable map key");
        if let Some(slot) = self.find_entry(types, hash_key, hash, &key) {
            if let Some(Some((_, _, current))) = self.entries.get_mut_unique(slot) {
                if matches!((&*current, &val), (Value::Unit, Value::Unit)) {
                    return Ok(());
                }
                *current = val;
                return Ok(());
            }
            let (stored, current) = self.entry_at(slot).expect("live slot");
            if matches!((current, &val), (Value::Unit, Value::Unit)) {
                return Ok(());
            }
            return self
                .entries
                .set(&heap.budget, slot, Some((hash, stored.clone(), val)));
        }
        if self.active as u64 == MO_LIMIT_COLLECTION_SIZE {
            return Err(HeapError::OutOfMemory);
        }
        self.insert_entry(heap, hash, key, val)?;
        Ok(())
    }

    pub fn remove_value(
        &mut self,
        types: &TypeTable,
        heap: &Heap,
        key: &Value,
    ) -> Result<Option<Value>, HeapError> {
        let hash_key = heap.hash_key();
        let Some(hash) = value_hash(types, hash_key, self.key_type, key) else {
            return Ok(None);
        };
        let Some(slot) = self.find_entry(types, hash_key, hash, key) else {
            return Ok(None);
        };
        let value = self.entry_at(slot).map(|(_, value)| value.clone());
        let budget = &heap.budget;
        self.index
            .remove(budget, hash, slot, || self.entries.set(budget, slot, None))?;
        self.active -= 1;
        if self.active == 0 {
            self.entries = MoList::default();
        } else if self.entries.len() > 16 && self.active * 2 < self.entries.len() {
            self.compact(heap);
        }
        Ok(value)
    }

    fn compact(&mut self, heap: &Heap) {
        let mut compact = Self::new(self.key_type, self.val_type);
        for (hash, key, value) in self.entries.iter().flatten() {
            if compact
                .insert_entry(heap, *hash, key.clone(), value.clone())
                .is_err()
            {
                return;
            }
        }
        *self = compact;
    }

    pub fn remove(
        &mut self,
        types: &TypeTable,
        heap: &Heap,
        key: &Value,
    ) -> Result<bool, HeapError> {
        self.remove_value(types, heap, key)
            .map(|removed| removed.is_some())
    }

    pub fn drain_values(&mut self, out: &mut Vec<Value>) {
        self.entries.drain_unique(|entry| {
            if let Some((_, key, val)) = entry {
                if key.needs_drop() {
                    out.push(key);
                }
                if val.needs_drop() {
                    out.push(val);
                }
            }
        });
        self.index = Hamt::default();
        self.active = 0;
    }
}

#[derive(Clone)]
pub struct MoSet {
    pub elem_type: u32,
    inner: MoMap,
}

impl MoSet {
    pub fn new(elem_type: u32) -> Self {
        Self {
            elem_type,
            inner: MoMap::new(elem_type, elem_type),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Value> {
        self.inner.iter().map(|(k, _)| k)
    }

    pub fn next_entry(&self, from: usize) -> Option<usize> {
        self.inner.next_entry(from)
    }

    pub fn entry_at(&self, slot: usize) -> Option<&Value> {
        self.inner.entry_at(slot).map(|(elem, _)| elem)
    }

    pub(crate) fn slots_for_hash(&self, hash: u64) -> HamtHit<'_> {
        self.inner.slots_for_hash(hash)
    }

    #[inline]
    pub fn contains(&self, types: &TypeTable, hash_key: [u64; 2], elem: &Value) -> bool {
        self.inner.contains_key(types, hash_key, elem)
    }

    #[inline]
    pub fn contains_int(&self, hash_key: [u64; 2], needle: i64) -> bool {
        if self.inner.is_empty() {
            return false;
        }
        let hash = mix(hash_key, u64::from(self.elem_type), needle as u64);
        match self.inner.index.get_hit(hash) {
            HamtHit::Empty => false,
            HamtHit::One(slot) => {
                matches!(self.inner.entry_at(slot), Some((Value::Int(stored), _)) if *stored == needle)
            }
            HamtHit::Many(slots) => slots.iter().any(|&slot| {
                matches!(self.inner.entry_at(slot), Some((Value::Int(stored), _)) if *stored == needle)
            }),
        }
    }

    pub fn add(&mut self, types: &TypeTable, heap: &Heap, elem: Value) -> Result<(), HeapError> {
        self.inner.set(types, heap, elem, Value::Unit)
    }

    #[inline]
    pub fn add_int(&mut self, heap: &Heap, needle: i64) -> Result<(), HeapError> {
        let hash = mix(heap.hash_key(), u64::from(self.elem_type), needle as u64);
        let entries = &mut self.inner.entries;
        let slot = entries.len();
        let active = self.inner.active;
        let budget = &heap.budget;
        let inserted = self.inner.index.insert_if_absent(
            budget,
            hash,
            slot,
            entries,
            |entries, existing| {
                matches!(
                    entries.get(existing),
                    Some(Some((_, Value::Int(stored), _))) if *stored == needle
                )
            },
            |entries| {
                if active as u64 == MO_LIMIT_COLLECTION_SIZE {
                    return Err(HeapError::OutOfMemory);
                }
                entries.push(
                    budget,
                    End::Back,
                    Some((hash, Value::Int(needle), Value::Unit)),
                )
            },
        )?;
        if inserted {
            self.inner.active += 1;
        }
        Ok(())
    }

    pub fn remove(
        &mut self,
        types: &TypeTable,
        heap: &Heap,
        elem: &Value,
    ) -> Result<bool, HeapError> {
        self.inner.remove(types, heap, elem)
    }

    pub fn drain_values(&mut self, out: &mut Vec<Value>) {
        self.inner.drain_values(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_bytecode::{NO_INDEX, TypeDef, TypeKind};

    #[test]
    fn shared_collision_buckets_and_order_survive_edits_and_compaction() -> Result<(), HeapError> {
        let types = TypeTable::finish(
            vec![TypeDef {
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
            }],
            Vec::new(),
        )
        .unwrap();
        let heap = Heap::new_with_hash_key(16 * 1024 * 1024, [0, 0]);
        let mut map = MoMap::new(0, 0);
        for key in 0..2048 {
            map.set(&types, &heap, Value::Int(key), Value::Int(key * 2))?;
        }
        let saved = map.clone();
        for key in (0..1536).rev() {
            assert_eq!(
                map.remove_value(&types, &heap, &Value::Int(key))?
                    .unwrap()
                    .as_int(),
                key * 2
            );
        }
        for key in 1536..2048 {
            map.set(&types, &heap, Value::Int(key), Value::Int(-key))?;
        }
        map.set(&types, &heap, Value::Int(1), Value::Int(-1))?;
        let mut decoded = Vec::new();
        let mut from = 0;
        while let Some(slot) = map.next_entry(from) {
            let (key, val) = map.entry_at(slot).unwrap();
            decoded.push((key.as_int(), val.as_int()));
            from = slot + 1;
        }
        assert!(
            decoded
                .into_iter()
                .eq((1536..2048).map(|value| (value, -value)).chain([(1, -1)]))
        );
        assert!(
            saved
                .iter()
                .map(|(k, v)| (k.as_int(), v.as_int()))
                .eq((0..2048).map(|key| (key, key * 2)))
        );
        assert_eq!(from, 1024);

        let mut collisions = MoMap::new(0, 0);
        for key in 0..32 {
            collisions.insert_entry(&heap, 1, Value::Int(key), Value::Int(key))?;
        }
        collisions.insert_entry(&heap, 1 | (1 << 63), Value::Int(99), Value::Int(99))?;
        assert_eq!(collisions.index.get(1).len(), 32);
        assert_eq!(collisions.index.get(1 | (1 << 63)), [32]);
        assert_eq!(
            collisions.find_entry(&types, heap.hash_key(), 1, &Value::Int(17)),
            Some(17)
        );
        assert_eq!(
            collisions.find_entry(&types, heap.hash_key(), 1, &Value::Int(99)),
            None
        );
        Ok(())
    }

    #[test]
    fn shared_set_add_int_duplicate_allocates_zero_hamt_bytes() -> Result<(), HeapError> {
        let types = TypeTable::finish(
            vec![TypeDef {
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
            }],
            Vec::new(),
        )
        .unwrap();
        let heap = Heap::new_with_hash_key(1024 * 1024, [1, 2]);
        let mut base = MoSet::new(0);
        for n in 0..256 {
            base.add(&types, &heap, Value::Int(n))?;
        }
        let kept = base.clone();
        let used_before = heap.budget.shared.used();
        for n in 0..256 {
            base.add_int(&heap, n)?;
        }
        assert_eq!(heap.budget.shared.used(), used_before);
        assert_eq!(base.len(), 256);
        assert_eq!(kept.len(), 256);

        let tight = Heap::new_with_hash_key(used_before, [1, 2]);
        let mut s = MoSet::new(0);
        for n in 0..256 {
            s.add(&types, &tight, Value::Int(n))?;
        }
        let alias = s.clone();
        for n in 0..256 {
            s.add_int(&tight, n)?;
        }
        assert_eq!(alias.len(), 256);
        assert_eq!(s.len(), 256);
        Ok(())
    }
}
