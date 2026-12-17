use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BigIntSign, BytecodeFile, Capability, CaseShape, TypeKind};
use mo_def::limits::{MO_LIMIT_SAVED_DEPTH, MO_LIMIT_SAVED_NODES};
use mo_heap::table::{MoMap, MoSet};
use mo_heap::{Heap, HeapError, HeapObj, ProcessPid, Value};
use mo_host::{HostContext, HostError, ProcessCapability, WorkerCapability};

use crate::actor_bridge::{ProcessActor, SendProcessActor, process_actor};
use crate::scheduler::ProcessesCap;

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
        cap: Arc<ProcessesCap>,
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
    pub(crate) estimated_bytes: usize,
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
            estimated_bytes: budget.bytes,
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
            TypeKind::Decimal => {
                budget.charge(16)?;
                Ok(Self::Decimal(value.as_decimal()))
            }
            TypeKind::Range => {
                budget.charge(16)?;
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
                let tag = value.as_tag();
                let case = &t.cases[tag as usize];
                let mut out = Vec::with_capacity(case.fields.len());
                budget.charge(16usize.saturating_add(case.fields.len().saturating_mul(8)))?;
                match file.types.case_shape(ty, tag) {
                    CaseShape::Empty => {}
                    CaseShape::Inline | CaseShape::Ref | CaseShape::Boxed => {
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
                if captures.len() != capture_types.len() {
                    return Err(SpawnSeedError::Untransferable);
                }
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
            TypeKind::Capability => {
                budget.charge(16)?;
                let cap = value.as_capability();
                if cap.kind == Capability::Args || cap.kind == Capability::Env {
                    budget.charge(host.capability_snapshot_bytes(value))?;
                }
                Self::snapshot_capability(host, value)
            }
        }
    }

    fn snapshot_capability(host: &mut HostContext, value: &Value) -> Result<Self, SpawnSeedError> {
        let cap = value.as_capability();
        match cap.kind {
            Capability::Processes => {
                let inner = cap
                    .inner
                    .downcast_ref::<Arc<ProcessesCap>>()
                    .map(Arc::clone)
                    .ok_or(SpawnSeedError::Untransferable)?;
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
                let inner: Rc<dyn std::any::Any> = Rc::new(cap);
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

    fn try_into_send(self) -> Result<SendSpawnSeed, Box<Self>> {
        match self {
            Self::Unit => Ok(SendSpawnSeed::Unit),
            Self::Bool(v) => Ok(SendSpawnSeed::Bool(v)),
            Self::Byte(v) => Ok(SendSpawnSeed::Byte(v)),
            Self::Int(v) => Ok(SendSpawnSeed::Int(v)),
            Self::Float(v) => Ok(SendSpawnSeed::Float(v)),
            Self::Char(v) => Ok(SendSpawnSeed::Char(v)),
            Self::Time(v) => Ok(SendSpawnSeed::Time(v)),
            Self::Duration(v) => Ok(SendSpawnSeed::Duration(v)),
            Self::Decimal(v) => Ok(SendSpawnSeed::Decimal(v)),
            Self::Range(a, b) => Ok(SendSpawnSeed::Range(a, b)),
            Self::Text(t) => Ok(SendSpawnSeed::Text(t)),
            Self::Bytes(b) => Ok(SendSpawnSeed::Bytes(b)),
            Self::BigInt(s, m) => Ok(SendSpawnSeed::BigInt(s, m)),
            Self::Tuple { layout, fields } => match try_vec_into_send(fields) {
                Ok(fields) => Ok(SendSpawnSeed::Tuple { layout, fields }),
                Err(fields) => Err(Box::new(Self::Tuple { layout, fields })),
            },
            Self::List(items) => match try_vec_into_send(items) {
                Ok(items) => Ok(SendSpawnSeed::List(items)),
                Err(items) => Err(Box::new(Self::List(items))),
            },
            Self::Set { elem_ty, items } => match try_vec_into_send(items) {
                Ok(items) => Ok(SendSpawnSeed::Set { elem_ty, items }),
                Err(items) => Err(Box::new(Self::Set { elem_ty, items })),
            },
            Self::Map {
                key_ty,
                val_ty,
                entries,
            } => {
                let mut converted = Vec::with_capacity(entries.len());
                let mut iter = entries.into_iter();
                while let Some((k, v)) = iter.next() {
                    match k.try_into_send() {
                        Ok(sk) => match v.try_into_send() {
                            Ok(sv) => converted.push((sk, sv)),
                            Err(orig_v) => {
                                let mut restored: Vec<(Self, Self)> = converted
                                    .into_iter()
                                    .map(|(ck, cv)| (ck.into_local(), cv.into_local()))
                                    .collect();
                                restored.push((sk.into_local(), *orig_v));
                                restored.extend(iter);
                                return Err(Box::new(Self::Map {
                                    key_ty,
                                    val_ty,
                                    entries: restored,
                                }));
                            }
                        },
                        Err(orig_k) => {
                            let mut restored: Vec<(Self, Self)> = converted
                                .into_iter()
                                .map(|(ck, cv)| (ck.into_local(), cv.into_local()))
                                .collect();
                            restored.push((*orig_k, v));
                            restored.extend(iter);
                            return Err(Box::new(Self::Map {
                                key_ty,
                                val_ty,
                                entries: restored,
                            }));
                        }
                    }
                }
                Ok(SendSpawnSeed::Map {
                    key_ty,
                    val_ty,
                    entries: converted,
                })
            }
            Self::Record { layout, fields } => match try_vec_into_send(fields) {
                Ok(fields) => Ok(SendSpawnSeed::Record { layout, fields }),
                Err(fields) => Err(Box::new(Self::Record { layout, fields })),
            },
            Self::Choice { ty, tag, fields } => match try_vec_into_send(fields) {
                Ok(fields) => Ok(SendSpawnSeed::Choice { ty, tag, fields }),
                Err(fields) => Err(Box::new(Self::Choice { ty, tag, fields })),
            },
            Self::Closure {
                layout,
                function,
                captures,
            } => match try_vec_into_send(captures) {
                Ok(captures) => Ok(SendSpawnSeed::Closure {
                    layout,
                    function,
                    captures,
                }),
                Err(captures) => Err(Box::new(Self::Closure {
                    layout,
                    function,
                    captures,
                })),
            },
            Self::Processes { ty, cap } => Ok(SendSpawnSeed::Processes { ty, cap }),
            Self::Pid { ty, pid } => Ok(SendSpawnSeed::Pid { ty, pid }),
            Self::MonitorRef { ty, id } => Ok(SendSpawnSeed::MonitorRef { ty, id }),
            Self::ProcessId { ty, id } => Ok(SendSpawnSeed::ProcessId { ty, id }),
            Self::Actor(actor) => match actor.try_into_send() {
                Ok(sa) => Ok(SendSpawnSeed::Actor(sa)),
                Err(orig) => Err(Box::new(Self::Actor(orig))),
            },
            Self::HostCap(cap) => match cap.try_into_worker() {
                Ok(wc) => Ok(SendSpawnSeed::HostCap(wc)),
                Err(orig) => Err(Box::new(Self::HostCap(*orig))),
            },
        }
    }
}

fn try_vec_into_send(items: Vec<SpawnSeed>) -> Result<Vec<SendSpawnSeed>, Vec<SpawnSeed>> {
    let mut converted = Vec::with_capacity(items.len());
    let mut iter = items.into_iter();
    while let Some(item) = iter.next() {
        match item.try_into_send() {
            Ok(s) => converted.push(s),
            Err(orig) => {
                let mut restored: Vec<SpawnSeed> = converted
                    .into_iter()
                    .map(SendSpawnSeed::into_local)
                    .collect();
                restored.push(*orig);
                restored.extend(iter);
                return Err(restored);
            }
        }
    }
    Ok(converted)
}

pub(crate) enum SendSpawnSeed {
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
        fields: Vec<SendSpawnSeed>,
    },
    List(Vec<SendSpawnSeed>),
    Set {
        elem_ty: u32,
        items: Vec<SendSpawnSeed>,
    },
    Map {
        key_ty: u32,
        val_ty: u32,
        entries: Vec<(SendSpawnSeed, SendSpawnSeed)>,
    },
    Record {
        layout: u32,
        fields: Vec<SendSpawnSeed>,
    },
    Choice {
        ty: u32,
        tag: u32,
        fields: Vec<SendSpawnSeed>,
    },
    Closure {
        layout: u32,
        function: u32,
        captures: Vec<SendSpawnSeed>,
    },
    Processes {
        ty: u32,
        cap: Arc<ProcessesCap>,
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
    Actor(SendProcessActor),
    HostCap(WorkerCapability),
}

pub(crate) struct SendWorkerClosureSeed {
    pub(crate) layout: u32,
    pub(crate) function: u32,
    pub(crate) captures: Vec<SendSpawnSeed>,
    pub(crate) estimated_bytes: usize,
}

impl WorkerClosureSeed {
    pub(crate) fn try_into_send(self) -> Result<SendWorkerClosureSeed, Self> {
        match try_vec_into_send(self.captures) {
            Ok(captures) => Ok(SendWorkerClosureSeed {
                layout: self.layout,
                function: self.function,
                captures,
                estimated_bytes: self.estimated_bytes,
            }),
            Err(captures) => Err(Self {
                layout: self.layout,
                function: self.function,
                captures,
                estimated_bytes: self.estimated_bytes,
            }),
        }
    }
}

impl SendWorkerClosureSeed {
    pub(crate) fn restore(
        self,
        heap: &Heap,
        types: &TypeTable,
        host: &mut HostContext,
    ) -> Result<Value, SpawnSeedError> {
        let mut captures = Vec::with_capacity(self.captures.len());
        for cap in self.captures {
            captures.push(cap.restore(heap, types, host)?);
        }
        Ok(heap.alloc_closure(self.layout, self.function, captures)?)
    }
}

impl SendSpawnSeed {
    fn into_local(self) -> SpawnSeed {
        match self {
            Self::Unit => SpawnSeed::Unit,
            Self::Bool(v) => SpawnSeed::Bool(v),
            Self::Byte(v) => SpawnSeed::Byte(v),
            Self::Int(v) => SpawnSeed::Int(v),
            Self::Float(v) => SpawnSeed::Float(v),
            Self::Char(v) => SpawnSeed::Char(v),
            Self::Time(v) => SpawnSeed::Time(v),
            Self::Duration(v) => SpawnSeed::Duration(v),
            Self::Decimal(v) => SpawnSeed::Decimal(v),
            Self::Range(a, b) => SpawnSeed::Range(a, b),
            Self::Text(t) => SpawnSeed::Text(t),
            Self::Bytes(b) => SpawnSeed::Bytes(b),
            Self::BigInt(s, m) => SpawnSeed::BigInt(s, m),
            Self::Tuple { layout, fields } => SpawnSeed::Tuple {
                layout,
                fields: fields.into_iter().map(Self::into_local).collect(),
            },
            Self::List(items) => SpawnSeed::List(items.into_iter().map(Self::into_local).collect()),
            Self::Set { elem_ty, items } => SpawnSeed::Set {
                elem_ty,
                items: items.into_iter().map(Self::into_local).collect(),
            },
            Self::Map {
                key_ty,
                val_ty,
                entries,
            } => SpawnSeed::Map {
                key_ty,
                val_ty,
                entries: entries
                    .into_iter()
                    .map(|(k, v)| (k.into_local(), v.into_local()))
                    .collect(),
            },
            Self::Record { layout, fields } => SpawnSeed::Record {
                layout,
                fields: fields.into_iter().map(Self::into_local).collect(),
            },
            Self::Choice { ty, tag, fields } => SpawnSeed::Choice {
                ty,
                tag,
                fields: fields.into_iter().map(Self::into_local).collect(),
            },
            Self::Closure {
                layout,
                function,
                captures,
            } => SpawnSeed::Closure {
                layout,
                function,
                captures: captures.into_iter().map(Self::into_local).collect(),
            },
            Self::Processes { ty, cap } => SpawnSeed::Processes { ty, cap },
            Self::Pid { ty, pid } => SpawnSeed::Pid { ty, pid },
            Self::MonitorRef { ty, id } => SpawnSeed::MonitorRef { ty, id },
            Self::ProcessId { ty, id } => SpawnSeed::ProcessId { ty, id },
            Self::Actor(sa) => SpawnSeed::Actor(sa.into_local()),
            Self::HostCap(wc) => SpawnSeed::HostCap(wc.into_process_capability()),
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
                let inner: Rc<dyn std::any::Any> = Rc::new(cap);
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

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<SendSpawnSeed>();
    assert_send::<SendWorkerClosureSeed>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::make_real_processes_capability;
    use mo_bytecode::{
        FunctionDef, FunctionKind, Header, LayoutDef, LayoutKind, NO_INDEX, TypeCase, TypeDef,
        TypeField,
    };

    fn base_td(kind: TypeKind) -> TypeDef {
        let is_reference = !matches!(
            kind,
            TypeKind::Unit
                | TypeKind::Bool
                | TypeKind::Byte
                | TypeKind::Int
                | TypeKind::Float
                | TypeKind::Char
                | TypeKind::Time
                | TypeKind::Duration
        );
        TypeDef {
            kind,
            parameters: Vec::new(),
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference,
            has_fields: false,
        }
    }

    fn cap_td(cap: Capability, params: Vec<u32>) -> TypeDef {
        let mut t = base_td(TypeKind::Capability);
        t.capability = Some(cap);
        t.parameters = params;
        t
    }

    fn build_test_file() -> (BytecodeFile, Vec<u32>, u32, u32, u32, u32) {
        let mut types = vec![
            base_td(TypeKind::Unit),
            base_td(TypeKind::Bool),
            base_td(TypeKind::Byte),
            base_td(TypeKind::Int),
            base_td(TypeKind::Float),
            base_td(TypeKind::Char),
            base_td(TypeKind::Time),
            base_td(TypeKind::Duration),
            base_td(TypeKind::Decimal),
            base_td(TypeKind::Range),
            base_td(TypeKind::Text),
            base_td(TypeKind::Bytes),
            base_td(TypeKind::BigInt),
        ];
        let mut layouts = Vec::new();

        let tuple_ty = types.len() as u32;
        let mut t = base_td(TypeKind::Tuple);
        t.parameters = vec![3, 10];
        t.has_fields = true;
        types.push(t);
        layouts.push(LayoutDef {
            kind: LayoutKind::Tuple,
            ty: tuple_ty,
            case_index: NO_INDEX,
            function: NO_INDEX,
            fields: vec![3, 10],
        });

        let list_ty = types.len() as u32;
        let mut t = base_td(TypeKind::List);
        t.parameters = vec![3];
        types.push(t);

        let set_ty = types.len() as u32;
        let mut t = base_td(TypeKind::Set);
        t.parameters = vec![3];
        types.push(t);

        let map_ty = types.len() as u32;
        let mut t = base_td(TypeKind::Map);
        t.parameters = vec![10, 3];
        types.push(t);

        let rec_ty = types.len() as u32;
        let mut t = base_td(TypeKind::Record);
        t.name = Some("Rec".to_string());
        t.has_fields = true;
        t.fields = vec![
            TypeField {
                name_idx: None,
                name: Some("a".to_string()),
                ty: 3,
            },
            TypeField {
                name_idx: None,
                name: Some("b".to_string()),
                ty: 10,
            },
        ];
        types.push(t);
        layouts.push(LayoutDef {
            kind: LayoutKind::Record,
            ty: rec_ty,
            case_index: NO_INDEX,
            function: NO_INDEX,
            fields: vec![3, 10],
        });

        let choice_ty = types.len() as u32;
        let mut t = base_td(TypeKind::Choice);
        t.name = Some("Ch".to_string());
        t.has_fields = true;
        t.cases = vec![
            TypeCase {
                name_idx: 0,
                name: "One".to_string(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: 3,
                }],
                unnamed: true,
            },
            TypeCase {
                name_idx: 1,
                name: "Two".to_string(),
                fields: vec![
                    TypeField {
                        name_idx: None,
                        name: None,
                        ty: 3,
                    },
                    TypeField {
                        name_idx: None,
                        name: None,
                        ty: 10,
                    },
                ],
                unnamed: true,
            },
        ];
        types.push(t);
        layouts.push(LayoutDef {
            kind: LayoutKind::Case,
            ty: choice_ty,
            case_index: 1,
            function: NO_INDEX,
            fields: vec![3, 10],
        });

        let inner_fn_ty = types.len() as u32;
        let mut t = base_td(TypeKind::Function);
        t.result = 0;
        types.push(t);
        let inner_closure_layout = layouts.len() as u32;
        layouts.push(LayoutDef {
            kind: LayoutKind::Closure,
            ty: inner_fn_ty,
            case_index: NO_INDEX,
            function: 1,
            fields: vec![3],
        });

        let pid_ty = types.len() as u32;
        types.push(cap_td(Capability::Pid, vec![3]));
        let mref_ty = types.len() as u32;
        types.push(cap_td(Capability::MonitorRef, vec![]));
        let proc_id_ty = types.len() as u32;
        types.push(cap_td(Capability::ProcessId, vec![]));
        let procs_ty = types.len() as u32;
        types.push(cap_td(Capability::Processes, vec![]));
        let mbox_ty = types.len() as u32;
        types.push(cap_td(Capability::Mailbox, vec![3]));

        let capture_types = vec![
            0,
            1,
            2,
            3,
            4,
            5,
            6,
            7,
            8,
            9,
            10,
            11,
            12,
            tuple_ty,
            list_ty,
            set_ty,
            map_ty,
            rec_ty,
            choice_ty,
            choice_ty,
            inner_fn_ty,
            pid_ty,
            mref_ty,
            proc_id_ty,
            procs_ty,
        ];

        let outer_fn_ty = types.len() as u32;
        let mut t = base_td(TypeKind::Function);
        t.result = 0;
        types.push(t);
        let outer_closure_layout = layouts.len() as u32;
        layouts.push(LayoutDef {
            kind: LayoutKind::Closure,
            ty: outer_fn_ty,
            case_index: NO_INDEX,
            function: 0,
            fields: capture_types.clone(),
        });

        let table = TypeTable::finish(types, layouts).expect("type table");
        let functions = vec![
            FunctionDef {
                name: 0,
                module: 0,
                kind: FunctionKind::Function,
                spec_code: false,
                parameters: Vec::new(),
                result_type: 0,
                capture_types: capture_types.clone(),
                register_types: Vec::new(),
                code: Vec::new(),
            },
            FunctionDef {
                name: 1,
                module: 0,
                kind: FunctionKind::Function,
                spec_code: false,
                parameters: Vec::new(),
                result_type: 0,
                capture_types: vec![3],
                register_types: Vec::new(),
                code: Vec::new(),
            },
        ];
        let file = BytecodeFile {
            header: Header {
                magic: *b"MOBC",
                major: 0,
                minor: 5,
                flags: 0,
                checksum: 0,
            },
            program_checksum: 0,
            strings: vec!["outer".to_string(), "inner".to_string()],
            types: table,
            constants: Vec::new(),
            globals: Vec::new(),
            init: Vec::new(),
            functions,
            code_offsets: vec![0, 0],
            modules: Vec::new(),
            files: Vec::new(),
            debug: Vec::new(),
            services: Vec::new(),
        };
        (
            file,
            capture_types,
            outer_closure_layout,
            inner_closure_layout,
            mbox_ty,
            choice_ty,
        )
    }

    #[test]
    fn spawn_seed_and_send_spawn_seed_roundtrip_all_types_and_reject_errors() {
        let (file, capture_types, outer_layout, inner_layout, mbox_ty, choice_ty) =
            build_test_file();
        let src_heap = Heap::new(8 * 1024 * 1024);
        let dst_heap = Heap::new(8 * 1024 * 1024);
        let send_heap = Heap::new(8 * 1024 * 1024);
        let mut host = HostContext::stdio(Vec::new(), Vec::new());

        let txt = src_heap.alloc_text("seed".to_string()).expect("text");
        let tuple_val = src_heap
            .construct(&file.types, 0, vec![Value::Int(1), txt.clone()])
            .expect("tuple");
        let list_val = src_heap
            .alloc_list(VecDeque::from(vec![Value::Int(2), Value::Int(3)]))
            .expect("list");
        let mut set = MoSet::new(3);
        set.add(&file.types, &src_heap, Value::Int(4)).expect("set");
        let set_val = src_heap.alloc_set(set).expect("alloc set");
        let mut map = MoMap::new(10, 3);
        map.set(&file.types, &src_heap, txt.clone(), Value::Int(5))
            .expect("map");
        let map_val = src_heap.alloc_map(map).expect("alloc map");
        let rec_val = src_heap
            .construct(&file.types, 1, vec![Value::Int(6), txt.clone()])
            .expect("rec");
        let ch_inline = src_heap
            .make_case(&file.types, choice_ty, 0, vec![Value::Int(7)])
            .expect("ch0");
        let ch_boxed = src_heap
            .make_case(&file.types, choice_ty, 1, vec![Value::Int(8), txt.clone()])
            .expect("ch1");
        let inner_closure = src_heap
            .alloc_closure(inner_layout, 1, vec![Value::Int(9)])
            .expect("inner closure");
        let pid_val = src_heap
            .alloc_capability(
                Capability::Pid,
                capture_types[21],
                Rc::new(ProcessPid {
                    scheduler_id: 1,
                    owner_pid: 2,
                    mailbox_id: 3,
                }),
            )
            .expect("pid");
        let mref_val = src_heap
            .alloc_capability(Capability::MonitorRef, capture_types[22], Rc::new(11u64))
            .expect("mref");
        let proc_id_val = src_heap
            .alloc_capability(Capability::ProcessId, capture_types[23], Rc::new(22u64))
            .expect("proc_id");
        let procs_val =
            make_real_processes_capability(&src_heap, capture_types[24]).expect("procs");

        let captures = vec![
            Value::Unit,
            Value::Bool(true),
            Value::Byte(9),
            Value::Int(-10),
            Value::Float(1.5),
            Value::Char('z'),
            Value::Time(100),
            Value::Duration(200),
            src_heap.decimal(300).expect("dec"),
            src_heap.range(1, 5).expect("range"),
            txt.clone(),
            src_heap.alloc_bytes(vec![4, 5]).expect("bytes"),
            src_heap
                .alloc_bigint(BigIntSign::Positive, vec![6, 7])
                .expect("bigint"),
            tuple_val,
            list_val,
            set_val,
            map_val,
            rec_val,
            ch_inline,
            ch_boxed,
            inner_closure,
            pid_val,
            mref_val,
            proc_id_val,
            procs_val,
        ];
        let outer = src_heap
            .alloc_closure(outer_layout, 0, captures)
            .expect("outer closure");

        let seed1 = WorkerClosureSeed::snapshot(&src_heap, &file, &mut host, &outer, 1024 * 1024)
            .expect("snapshot 1");
        let restored1 = seed1
            .restore(&dst_heap, &file.types, &mut host)
            .expect("restore 1");
        assert!(matches!(
            restored1.as_heap_ref().obj(),
            HeapObj::Closure { function: 0, .. }
        ));

        let seed2 = WorkerClosureSeed::snapshot(&src_heap, &file, &mut host, &outer, 1024 * 1024)
            .expect("snapshot 2");
        let send_seed = seed2.try_into_send().ok().expect("all captures are Send");
        let restored2 = send_seed
            .restore(&send_heap, &file.types, &mut host)
            .expect("send restore");
        assert!(matches!(
            restored2.as_heap_ref().obj(),
            HeapObj::Closure { function: 0, .. }
        ));

        assert_eq!(
            WorkerClosureSeed::snapshot(&src_heap, &file, &mut host, &outer, 16).err(),
            Some(SpawnSeedError::ChildOutOfMemory)
        );
        assert_eq!(
            WorkerClosureSeed::snapshot(&src_heap, &file, &mut host, &txt, 1024).err(),
            Some(SpawnSeedError::Untransferable)
        );
        let mbox = src_heap
            .alloc_capability(Capability::Mailbox, mbox_ty, Rc::new(()))
            .expect("mbox");
        let mut budget = SnapshotBudget {
            bytes: 0,
            limit: 1024,
            nodes: 0,
        };
        assert_eq!(
            SpawnSeed::snapshot_inner(&src_heap, &file, &mut host, mbox_ty, &mbox, 0, &mut budget)
                .err(),
            Some(SpawnSeedError::Untransferable)
        );
        assert_eq!(
            SpawnSeed::snapshot_inner(
                &src_heap,
                &file,
                &mut host,
                3,
                &Value::Int(1),
                MO_LIMIT_SAVED_DEPTH as u32,
                &mut budget
            )
            .err(),
            Some(SpawnSeedError::Depth)
        );
        budget.nodes = MO_LIMIT_SAVED_NODES as u32;
        assert_eq!(
            SpawnSeed::snapshot_inner(
                &src_heap,
                &file,
                &mut host,
                3,
                &Value::Int(1),
                0,
                &mut budget
            )
            .err(),
            Some(SpawnSeedError::Nodes)
        );
        assert_eq!(
            SpawnSeedError::from(HostError::OutOfMemory {
                value_bytes_limit: false
            }),
            SpawnSeedError::OutOfMemory
        );
        assert_eq!(
            SpawnSeedError::from(HostError::Internal { reason: "x" }),
            SpawnSeedError::Untransferable
        );
    }
}
