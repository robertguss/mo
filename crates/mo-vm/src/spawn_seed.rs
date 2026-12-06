use std::collections::VecDeque;
use std::rc::Rc;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BigIntSign, BytecodeFile, Capability, CaseShape, TypeKind};
use mo_def::limits::{MO_LIMIT_SAVED_DEPTH, MO_LIMIT_SAVED_NODES};
use mo_heap::table::{MoMap, MoSet};
use mo_heap::{Heap, HeapError, HeapObj, ProcessPid, Value};
use mo_host::{HostContext, HostError, ProcessCapability};

use crate::scheduler::ProcessesCap;
use crate::simulation::{ProcessActor, process_actor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnSeedError {
    Depth,
    Nodes,
    Untransferable,
    OutOfMemory,
    ChildOutOfMemory,
}

impl From<HeapError> for SpawnSeedError {
    fn from(_: HeapError) -> Self {
        Self::OutOfMemory
    }
}

impl From<HostError> for SpawnSeedError {
    fn from(err: HostError) -> Self {
        match err {
            HostError::OutOfMemory { .. } => Self::OutOfMemory,
            _ => Self::Untransferable,
        }
    }
}

pub(crate) enum SpawnSeed {
    Unit,
    Bool(bool),
    Byte(u8),
    Int(i64),
    Float(f64),
    Char(char),
    Time(i64),
    Duration(i64),
    Decimal(i128),
    Range(i64, i64),
    Text(String),
    Bytes(Vec<u8>),
    BigInt(BigIntSign, Vec<u8>),
    Tuple {
        layout: u32,
        fields: Vec<SpawnSeed>,
    },
    List(Vec<SpawnSeed>),
    Set {
        elem_ty: u32,
        items: Vec<SpawnSeed>,
    },
    Map {
        key_ty: u32,
        val_ty: u32,
        entries: Vec<(SpawnSeed, SpawnSeed)>,
    },
    Record {
        layout: u32,
        fields: Vec<SpawnSeed>,
    },
    Choice {
        ty: u32,
        tag: u32,
        fields: Vec<SpawnSeed>,
    },
    Closure {
        layout: u32,
        function: u32,
        captures: Vec<SpawnSeed>,
    },
    Processes {
        ty: u32,
        cap: Rc<ProcessesCap>,
    },
    Pid {
        ty: u32,
        pid: ProcessPid,
    },
    MonitorRef {
        ty: u32,
        id: u64,
    },
    ProcessId {
        ty: u32,
        id: u64,
    },
    Actor(ProcessActor),
    HostCap(ProcessCapability),
}

pub(crate) struct WorkerClosureSeed {
    pub(crate) layout: u32,
    pub(crate) function: u32,
    pub(crate) captures: Vec<SpawnSeed>,
}

struct SnapshotBudget {
    bytes: usize,
    limit: usize,
    nodes: u32,
}

impl SnapshotBudget {
    fn charge(&mut self, add_bytes: usize) -> Result<(), SpawnSeedError> {
        self.bytes = self.bytes.saturating_add(add_bytes);
        if self.bytes > self.limit {
            return Err(SpawnSeedError::ChildOutOfMemory);
        }
        Ok(())
    }

    fn step_node(&mut self, depth: u32) -> Result<(), SpawnSeedError> {
        if u64::from(depth) >= MO_LIMIT_SAVED_DEPTH {
            return Err(SpawnSeedError::Depth);
        }
        if u64::from(self.nodes) >= MO_LIMIT_SAVED_NODES {
            return Err(SpawnSeedError::Nodes);
        }
        self.nodes += 1;
        Ok(())
    }
}

impl WorkerClosureSeed {
    pub(crate) fn snapshot(
        heap: &Heap,
        file: &BytecodeFile,
        host: &mut HostContext,
        closure_val: &Value,
        byte_limit: usize,
    ) -> Result<Self, SpawnSeedError> {
        let HeapObj::Closure {
            layout,
            function,
            captures,
        } = closure_val.as_heap_ref().obj()
        else {
            return Err(SpawnSeedError::Untransferable);
        };
        let capture_types = &file.functions[*function as usize].capture_types;
        if captures.len() != capture_types.len() {
            return Err(SpawnSeedError::Untransferable);
        }
        let mut budget = SnapshotBudget {
            bytes: 0,
            limit: byte_limit,
            nodes: 0,
        };
        budget.charge(captures.len().saturating_mul(8))?;
        let mut seeded = Vec::with_capacity(captures.len());
        for (val, &ty) in captures.iter().zip(capture_types) {
            seeded.push(SpawnSeed::snapshot_inner(
                heap,
                file,
                host,
                ty,
                val,
                0,
                &mut budget,
            )?);
        }
        Ok(Self {
            layout: *layout,
            function: *function,
            captures: seeded,
        })
    }

    pub(crate) fn restore(
        self,
        heap: &Heap,
        types: &TypeTable,
        host: &mut HostContext,
    ) -> Result<Value, SpawnSeedError> {
        let mut captures = Vec::with_capacity(self.captures.len());
        for seed in self.captures {
            captures.push(seed.restore(heap, types, host)?);
        }
        Ok(heap.alloc_closure(self.layout, self.function, captures)?)
    }
}

impl SpawnSeed {
    fn snapshot_inner(
        heap: &Heap,
        file: &BytecodeFile,
        host: &mut HostContext,
        ty: u32,
        value: &Value,
        depth: u32,
        budget: &mut SnapshotBudget,
    ) -> Result<Self, SpawnSeedError> {
        budget.step_node(depth)?;

        let t = file.types.get(ty);
        match t.kind {
            TypeKind::Unit => Ok(Self::Unit),
            TypeKind::Bool => Ok(Self::Bool(value.as_bool())),
            TypeKind::Byte => Ok(Self::Byte(value.as_byte())),
            TypeKind::Int => Ok(Self::Int(value.as_int())),
            TypeKind::Float => Ok(Self::Float(value.as_float())),
            TypeKind::Char => Ok(Self::Char(value.as_char())),
            TypeKind::Time => Ok(Self::Time(value.as_time())),
            TypeKind::Duration => Ok(Self::Duration(value.as_duration())),
            TypeKind::Decimal => Ok(Self::Decimal(value.as_decimal())),
            TypeKind::Range => {
                let (start, end) = value.as_range();
                Ok(Self::Range(start, end))
            }
            TypeKind::Text => {
                let s = value.as_text();
                budget.charge(16usize.saturating_add(s.len()))?;
                Ok(Self::Text(s.to_owned()))
            }
            TypeKind::Bytes => {
                let b = value.as_bytes();
                budget.charge(16usize.saturating_add(b.len()))?;
                Ok(Self::Bytes(b.to_vec()))
            }
            TypeKind::BigInt => {
                let (sign, mag) = value.as_bigint();
                budget.charge(16usize.saturating_add(mag.len()))?;
                Ok(Self::BigInt(sign, mag.to_vec()))
            }
            TypeKind::Tuple => {
                let HeapObj::Tuple { layout, fields } = value.as_heap_ref().obj() else {
                    return Err(SpawnSeedError::Untransferable);
                };
                budget.charge(16usize.saturating_add(fields.len().saturating_mul(8)))?;
                let mut out = Vec::with_capacity(fields.len());
                for (val, &field_ty) in fields.iter().zip(&t.parameters) {
                    out.push(Self::snapshot_inner(
                        heap,
                        file,
                        host,
                        field_ty,
                        val,
                        depth + 1,
                        budget,
                    )?);
                }
                Ok(Self::Tuple {
                    layout: *layout,
                    fields: out,
                })
            }
            TypeKind::List => {
                let elem_ty = t.parameters[0];
                let list = value.as_list();
                budget.charge(16usize.saturating_add(list.len().saturating_mul(8)))?;
                let mut out = Vec::with_capacity(list.len());
                for item in list {
                    out.push(Self::snapshot_inner(
                        heap,
                        file,
                        host,
                        elem_ty,
                        item,
                        depth + 1,
                        budget,
                    )?);
                }
                Ok(Self::List(out))
            }
            TypeKind::Set => {
                let elem_ty = t.parameters[0];
                let set = value.as_set();
                budget.charge(16usize.saturating_add(set.len().saturating_mul(8)))?;
                let mut out = Vec::with_capacity(set.len());
                for item in set.iter() {
                    out.push(Self::snapshot_inner(
                        heap,
                        file,
                        host,
                        elem_ty,
                        item,
                        depth + 1,
                        budget,
                    )?);
                }
                Ok(Self::Set {
                    elem_ty,
                    items: out,
                })
            }
            TypeKind::Map => {
                let key_ty = t.parameters[0];
                let val_ty = t.parameters[1];
                let map = value.as_map();
                budget.charge(16usize.saturating_add(map.len().saturating_mul(16)))?;
                let mut out = Vec::with_capacity(map.len());
                for (k, v) in map.iter() {
                    let ks = Self::snapshot_inner(heap, file, host, key_ty, k, depth + 1, budget)?;
                    let vs = Self::snapshot_inner(heap, file, host, val_ty, v, depth + 1, budget)?;
                    out.push((ks, vs));
                }
                Ok(Self::Map {
                    key_ty,
                    val_ty,
                    entries: out,
                })
            }
            TypeKind::Record => {
                let HeapObj::Record { layout, fields } = value.as_heap_ref().obj() else {
                    return Err(SpawnSeedError::Untransferable);
                };
                budget.charge(16usize.saturating_add(fields.len().saturating_mul(8)))?;
                let mut out = Vec::with_capacity(fields.len());
                for (val, field_def) in fields.iter().zip(&t.fields) {
                    out.push(Self::snapshot_inner(
                        heap,
                        file,
                        host,
                        field_def.ty,
                        val,
                        depth + 1,
                        budget,
                    )?);
                }
                Ok(Self::Record {
                    layout: *layout,
                    fields: out,
                })
            }
            TypeKind::Choice => {
                if t.name.as_deref() == Some(mo_def::API_TEST_APP) {
                    return Err(SpawnSeedError::Untransferable);
                }
                let tag = value.as_tag();
                let case = &t.cases[tag as usize];
                let mut out = Vec::with_capacity(case.fields.len());
                match file.types.case_shape(ty, tag) {
                    CaseShape::Empty => {}
                    CaseShape::Inline | CaseShape::Ref | CaseShape::Boxed => {
                        budget.charge(case.fields.len().saturating_mul(8))?;
                        for (idx, field_def) in case.fields.iter().enumerate() {
                            let child =
                                heap.extract_case_field(&file.types, ty, value, tag, idx as u32);
                            out.push(Self::snapshot_inner(
                                heap,
                                file,
                                host,
                                field_def.ty,
                                &child,
                                depth + 1,
                                budget,
                            )?);
                        }
                    }
                }
                Ok(Self::Choice {
                    ty,
                    tag,
                    fields: out,
                })
            }
            TypeKind::Function | TypeKind::Env => {
                let HeapObj::Closure {
                    layout,
                    function,
                    captures,
                } = value.as_heap_ref().obj()
                else {
                    return Err(SpawnSeedError::Untransferable);
                };
                budget.charge(16usize.saturating_add(captures.len().saturating_mul(8)))?;
                let capture_types = &file.functions[*function as usize].capture_types;
                let mut out = Vec::with_capacity(captures.len());
                for (val, &cap_ty) in captures.iter().zip(capture_types) {
                    out.push(Self::snapshot_inner(
                        heap,
                        file,
                        host,
                        cap_ty,
                        val,
                        depth + 1,
                        budget,
                    )?);
                }
                Ok(Self::Closure {
                    layout: *layout,
                    function: *function,
                    captures: out,
                })
            }
            TypeKind::Capability => Self::snapshot_capability(host, value),
        }
    }

    fn snapshot_capability(host: &mut HostContext, value: &Value) -> Result<Self, SpawnSeedError> {
        let cap = value.as_capability();
        match cap.kind {
            Capability::Processes => {
                let inner = cap
                    .inner
                    .clone()
                    .downcast::<ProcessesCap>()
                    .map_err(|_| SpawnSeedError::Untransferable)?;
                Ok(Self::Processes {
                    ty: cap.type_idx,
                    cap: inner,
                })
            }
            Capability::Pid => {
                let pid = cap
                    .inner
                    .downcast_ref::<ProcessPid>()
                    .copied()
                    .ok_or(SpawnSeedError::Untransferable)?;
                Ok(Self::Pid {
                    ty: cap.type_idx,
                    pid,
                })
            }
            Capability::MonitorRef => {
                let id = cap
                    .inner
                    .downcast_ref::<u64>()
                    .copied()
                    .ok_or(SpawnSeedError::Untransferable)?;
                Ok(Self::MonitorRef {
                    ty: cap.type_idx,
                    id,
                })
            }
            Capability::ProcessId => {
                let id = cap
                    .inner
                    .downcast_ref::<u64>()
                    .copied()
                    .ok_or(SpawnSeedError::Untransferable)?;
                Ok(Self::ProcessId {
                    ty: cap.type_idx,
                    id,
                })
            }
            Capability::Simulation => process_actor(value)
                .map(Self::Actor)
                .ok_or(SpawnSeedError::Untransferable),
            Capability::Mailbox
            | Capability::File
            | Capability::Connection
            | Capability::Database
            | Capability::Process
            | Capability::Random
            | Capability::HttpListener
            | Capability::HttpExchange
            | Capability::HttpBodyReader
            | Capability::HttpBodyWriter
            | Capability::HttpSseStream
            | Capability::HttpWebSocket => Err(SpawnSeedError::Untransferable),
            Capability::Args
            | Capability::Env
            | Capability::Console
            | Capability::Files
            | Capability::ReadFiles
            | Capability::Clock
            | Capability::Network
            | Capability::Sqlite
            | Capability::Command
            | Capability::SecureRandom
            | Capability::HttpServer => host
                .fork_process_capability(value)
                .map(Self::HostCap)
                .ok_or(SpawnSeedError::Untransferable),
        }
    }

    fn restore(
        self,
        heap: &Heap,
        types: &TypeTable,
        host: &mut HostContext,
    ) -> Result<Value, SpawnSeedError> {
        match self {
            Self::Unit => Ok(Value::Unit),
            Self::Bool(v) => Ok(Value::Bool(v)),
            Self::Byte(v) => Ok(Value::Byte(v)),
            Self::Int(v) => Ok(Value::Int(v)),
            Self::Float(v) => Ok(Value::Float(v)),
            Self::Char(v) => Ok(Value::Char(v)),
            Self::Time(v) => Ok(Value::Time(v)),
            Self::Duration(v) => Ok(Value::Duration(v)),
            Self::Decimal(v) => Ok(heap.decimal(v)?),
            Self::Range(start, end) => Ok(heap.range(start, end)?),
            Self::Text(text) => Ok(heap.alloc_text(text)?),
            Self::Bytes(bytes) => Ok(heap.alloc_bytes(bytes)?),
            Self::BigInt(sign, mag) => Ok(heap.alloc_bigint(sign, mag)?),
            Self::Tuple { layout, fields } => {
                let mut out = Vec::with_capacity(fields.len());
                for f in fields {
                    out.push(f.restore(heap, types, host)?);
                }
                Ok(heap.construct(types, layout, out)?)
            }
            Self::List(items) => {
                let mut out = VecDeque::with_capacity(items.len());
                for item in items {
                    out.push_back(item.restore(heap, types, host)?);
                }
                Ok(heap.alloc_list(out)?)
            }
            Self::Set { elem_ty, items } => {
                let mut set = MoSet::new(elem_ty);
                for item in items {
                    let v = item.restore(heap, types, host)?;
                    set.add(types, heap, v)?;
                }
                Ok(heap.alloc_set(set)?)
            }
            Self::Map {
                key_ty,
                val_ty,
                entries,
            } => {
                let mut map = MoMap::new(key_ty, val_ty);
                for (k, v) in entries {
                    let kv = k.restore(heap, types, host)?;
                    let vv = v.restore(heap, types, host)?;
                    map.set(types, heap, kv, vv)?;
                }
                Ok(heap.alloc_map(map)?)
            }
            Self::Record { layout, fields } => {
                let mut out = Vec::with_capacity(fields.len());
                for f in fields {
                    out.push(f.restore(heap, types, host)?);
                }
                Ok(heap.construct(types, layout, out)?)
            }
            Self::Choice { ty, tag, fields } => {
                let mut out = Vec::with_capacity(fields.len());
                for f in fields {
                    out.push(f.restore(heap, types, host)?);
                }
                Ok(heap.make_case(types, ty, tag, out)?)
            }
            Self::Closure {
                layout,
                function,
                captures,
            } => {
                let mut out = Vec::with_capacity(captures.len());
                for c in captures {
                    out.push(c.restore(heap, types, host)?);
                }
                Ok(heap.alloc_closure(layout, function, out)?)
            }
            Self::Processes { ty, cap } => {
                let inner: Rc<dyn std::any::Any> = cap;
                Ok(heap.alloc_capability(Capability::Processes, ty, inner)?)
            }
            Self::Pid { ty, pid } => {
                Ok(heap.alloc_capability(Capability::Pid, ty, Rc::new(pid))?)
            }
            Self::MonitorRef { ty, id } => {
                Ok(heap.alloc_capability(Capability::MonitorRef, ty, Rc::new(id))?)
            }
            Self::ProcessId { ty, id } => {
                Ok(heap.alloc_capability(Capability::ProcessId, ty, Rc::new(id))?)
            }
            Self::Actor(actor) => Ok(actor.restore(heap)?),
            Self::HostCap(cap) => Ok(cap.restore(host, heap, types)?),
        }
    }
}
