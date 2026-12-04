use mo_bytecode::types::TypeTable;
use mo_def::limits::MO_LIMIT_COLLECTION_SIZE;

use crate::equal::value_equal;
use crate::hamt::Hamt;
use crate::hash::value_hash;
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
}

impl MoMap {
    pub fn new(key_type: u32, val_type: u32) -> Self {
        Self {
            key_type,
            val_type,
            entries: MoList::default(),
            index: Hamt::default(),
            active: 0,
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

    fn find_entry(
        &self,
        types: &TypeTable,
        hash_key: [u64; 2],
        hash: u64,
        key: &Value,
    ) -> Option<usize> {
        self.index.get(hash).iter().copied().find(|&slot| {
            self.entry_at(slot)
                .is_some_and(|(stored, _)| value_equal(types, hash_key, self.key_type, stored, key))
        })
    }

    pub fn get(&self, types: &TypeTable, hash_key: [u64; 2], key: &Value) -> Option<&Value> {
        if self.is_empty() {
            return None;
        }
        let hash = value_hash(types, hash_key, self.key_type, key)?;
        let slot = self.find_entry(types, hash_key, hash, key)?;
        self.entry_at(slot).map(|(_, v)| v)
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

    #[expect(
        clippy::expect_used,
        reason = "verified bytecode guarantees Map keys implement Hash and indexed slots have entries"
    )]
    pub fn set(
        &mut self,
        types: &TypeTable,
        heap: &Heap,
        key: Value,
        val: Value,
    ) -> Result<(), HeapError> {
        let hash_key = heap.hash_key();
        let hash = value_hash(types, hash_key, self.key_type, &key).expect("hashable map key");
        if let Some(slot) = self.find_entry(types, hash_key, hash, &key) {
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
        self.insert_entry(heap, hash, key, val)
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
                out.push(key);
                out.push(val);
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

    pub fn contains(&self, types: &TypeTable, hash_key: [u64; 2], elem: &Value) -> bool {
        self.inner.contains_key(types, hash_key, elem)
    }

    pub fn add(&mut self, types: &TypeTable, heap: &Heap, elem: Value) -> Result<(), HeapError> {
        self.inner.set(types, heap, elem, Value::Unit)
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
}
