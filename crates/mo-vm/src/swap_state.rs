use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use mo_bytecode::{BytecodeFile, Capability, CaseShape, TypeKind};
use mo_def::limits::{MO_LIMIT_SAVED_DEPTH, MO_LIMIT_SAVED_NODES};
use mo_heap::saved::{
    SavedError, decode_process_message, encode_process_message, write_process_schema,
};
use mo_heap::table::{MoMap, MoSet};
use mo_heap::{Heap, HeapObj, MailboxHandle, ProcessPid, Value};

use crate::ActorBackend;
use crate::simulation::{ActorRebindError, rebind_actor_for_swap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapStateError {
    NotOwner,
    SchemaMismatch,
    UntransferableState,
    OutOfMemory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetainedMailbox {
    pub(crate) mailbox_id: u64,
    pub(crate) old_msg_ty: u32,
    pub(crate) cur_msg_ty: u32,
}

pub(crate) struct SwapStateCtx<'a> {
    pub(crate) old_file: &'a BytecodeFile,
    pub(crate) cur_file: &'a BytecodeFile,
    pub(crate) old_actors_by_name: &'a HashMap<String, u32>,
    pub(crate) cur_actors_by_name: &'a HashMap<String, u32>,
    pub(crate) cur_external_actors: &'a HashMap<u32, Arc<dyn ActorBackend>>,
    pub(crate) same_generation: bool,
    pub(crate) scheduler_id: u64,
    pub(crate) owner_pid: u64,
    pub(crate) src_heap: &'a Heap,
    pub(crate) dst_heap: &'a Heap,
    pub(crate) retained_mailboxes: Vec<RetainedMailbox>,
    nodes: u32,
}

impl<'a> SwapStateCtx<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "swap context binds source and target generations, actor maps, process identity, and heaps"
    )]
    pub(crate) fn new(
        old_file: &'a BytecodeFile,
        cur_file: &'a BytecodeFile,
        old_actors_by_name: &'a HashMap<String, u32>,
        cur_actors_by_name: &'a HashMap<String, u32>,
        cur_external_actors: &'a HashMap<u32, Arc<dyn ActorBackend>>,
        same_generation: bool,
        scheduler_id: u64,
        owner_pid: u64,
        src_heap: &'a Heap,
        dst_heap: &'a Heap,
    ) -> Self {
        Self {
            old_file,
            cur_file,
            old_actors_by_name,
            cur_actors_by_name,
            cur_external_actors,
            same_generation,
            scheduler_id,
            owner_pid,
            src_heap,
            dst_heap,
            retained_mailboxes: Vec::new(),
            nodes: 0,
        }
    }

    pub(crate) fn rehydrate(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
    ) -> Result<Value, SwapStateError> {
        self.rehydrate_inner(old_ty, cur_ty, old_val, 0)
    }

    fn step_node(&mut self, depth: u32) -> Result<(), SwapStateError> {
        if u64::from(depth) >= MO_LIMIT_SAVED_DEPTH || u64::from(self.nodes) >= MO_LIMIT_SAVED_NODES
        {
            return Err(SwapStateError::UntransferableState);
        }
        self.nodes += 1;
        Ok(())
    }

    fn try_pure_saved_rehydrate(
        &self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
    ) -> Option<Result<Value, SwapStateError>> {
        let mut old_schema = Vec::new();
        if write_process_schema(&self.old_file.types, old_ty, &mut old_schema).is_err() {
            return None;
        }
        let mut cur_schema = Vec::new();
        if write_process_schema(&self.cur_file.types, cur_ty, &mut cur_schema).is_err() {
            return Some(Err(SwapStateError::SchemaMismatch));
        }
        if old_schema != cur_schema {
            return Some(Err(SwapStateError::SchemaMismatch));
        }
        let limit = self.dst_heap.budget().limit().max(64 * 1024);
        let wire = match encode_process_message(&self.old_file.types, old_ty, old_val, limit) {
            Ok(w) => w,
            Err(SavedError::TooLarge | SavedError::Memory) => {
                return Some(Err(SwapStateError::OutOfMemory));
            }
            Err(SavedError::Depth | SavedError::Nodes) => {
                return Some(Err(SwapStateError::UntransferableState));
            }
            Err(SavedError::Invalid) => return Some(Err(SwapStateError::SchemaMismatch)),
        };
        match decode_process_message(self.dst_heap, &self.cur_file.types, cur_ty, &wire) {
            Ok(v) => Some(Ok(v)),
            Err(SavedError::Memory | SavedError::TooLarge) => {
                Some(Err(SwapStateError::OutOfMemory))
            }
            Err(SavedError::Depth | SavedError::Nodes) => {
                Some(Err(SwapStateError::UntransferableState))
            }
            Err(SavedError::Invalid) => Some(Err(SwapStateError::SchemaMismatch)),
        }
    }

    fn rehydrate_inner(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
        depth: u32,
    ) -> Result<Value, SwapStateError> {
        self.step_node(depth)?;
        if let Some(res) = self.try_pure_saved_rehydrate(old_ty, cur_ty, old_val) {
            return res;
        }

        let ot = self.old_file.types.get(old_ty);
        let ct = self.cur_file.types.get(cur_ty);
        if matches!(ot.kind, TypeKind::Function | TypeKind::Env)
            || matches!(ct.kind, TypeKind::Function | TypeKind::Env)
        {
            return Err(SwapStateError::UntransferableState);
        }
        if ot.kind != ct.kind {
            return Err(SwapStateError::SchemaMismatch);
        }

        match ot.kind {
            TypeKind::Tuple => self.rehydrate_tuple(old_ty, cur_ty, old_val, depth),
            TypeKind::List => self.rehydrate_list(old_ty, cur_ty, old_val, depth),
            TypeKind::Set => self.rehydrate_set(old_ty, cur_ty, old_val, depth),
            TypeKind::Map => self.rehydrate_map(old_ty, cur_ty, old_val, depth),
            TypeKind::Record => self.rehydrate_record(old_ty, cur_ty, old_val, depth),
            TypeKind::Choice => self.rehydrate_choice(old_ty, cur_ty, old_val, depth),
            TypeKind::Capability => self.rehydrate_capability(old_ty, cur_ty, old_val),
            _ => Err(SwapStateError::SchemaMismatch),
        }
    }

    fn rehydrate_tuple(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
        depth: u32,
    ) -> Result<Value, SwapStateError> {
        let ot = self.old_file.types.get(old_ty);
        let ct = self.cur_file.types.get(cur_ty);
        if ot.parameters.len() != ct.parameters.len() {
            return Err(SwapStateError::SchemaMismatch);
        }
        let HeapObj::Tuple { fields, .. } = old_val.as_heap_ref().obj() else {
            return Err(SwapStateError::SchemaMismatch);
        };
        let mut out = Vec::with_capacity(fields.len());
        for ((val, &o_pty), &c_pty) in fields.iter().zip(&ot.parameters).zip(&ct.parameters) {
            out.push(self.rehydrate_inner(o_pty, c_pty, val, depth + 1)?);
        }
        let layout = self
            .cur_file
            .types
            .find_tuple_layout(cur_ty)
            .ok_or(SwapStateError::SchemaMismatch)?;
        self.dst_heap
            .construct(&self.cur_file.types, layout, out)
            .map_err(|_| SwapStateError::OutOfMemory)
    }

    fn rehydrate_list(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
        depth: u32,
    ) -> Result<Value, SwapStateError> {
        let o_elem = self.old_file.types.get(old_ty).parameters[0];
        let c_elem = self.cur_file.types.get(cur_ty).parameters[0];
        self.verify_type_structure(o_elem, c_elem, depth + 1)?;
        let list = old_val.as_list();
        let mut out = VecDeque::with_capacity(list.len());
        for item in list.iter() {
            out.push_back(self.rehydrate_inner(o_elem, c_elem, item, depth + 1)?);
        }
        self.dst_heap
            .alloc_list(out)
            .map_err(|_| SwapStateError::OutOfMemory)
    }

    fn rehydrate_set(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
        depth: u32,
    ) -> Result<Value, SwapStateError> {
        let o_elem = self.old_file.types.get(old_ty).parameters[0];
        let c_elem = self.cur_file.types.get(cur_ty).parameters[0];
        self.verify_type_structure(o_elem, c_elem, depth + 1)?;
        let set = old_val.as_set();
        let mut out = MoSet::new(c_elem);
        for item in set.iter() {
            let v = self.rehydrate_inner(o_elem, c_elem, item, depth + 1)?;
            out.add(&self.cur_file.types, self.dst_heap, v)
                .map_err(|_| SwapStateError::OutOfMemory)?;
        }
        self.dst_heap
            .alloc_set(out)
            .map_err(|_| SwapStateError::OutOfMemory)
    }

    fn rehydrate_map(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
        depth: u32,
    ) -> Result<Value, SwapStateError> {
        let ot = self.old_file.types.get(old_ty);
        let ct = self.cur_file.types.get(cur_ty);
        let (ok_ty, ov_ty) = (ot.parameters[0], ot.parameters[1]);
        let (ck_ty, cv_ty) = (ct.parameters[0], ct.parameters[1]);
        self.verify_type_structure(ok_ty, ck_ty, depth + 1)?;
        self.verify_type_structure(ov_ty, cv_ty, depth + 1)?;
        let map = old_val.as_map();
        let mut out = MoMap::new(ck_ty, cv_ty);
        for (k, v) in map.iter() {
            let rk = self.rehydrate_inner(ok_ty, ck_ty, k, depth + 1)?;
            let rv = self.rehydrate_inner(ov_ty, cv_ty, v, depth + 1)?;
            out.set(&self.cur_file.types, self.dst_heap, rk, rv)
                .map_err(|_| SwapStateError::OutOfMemory)?;
        }
        self.dst_heap
            .alloc_map(out)
            .map_err(|_| SwapStateError::OutOfMemory)
    }

    fn rehydrate_record(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
        depth: u32,
    ) -> Result<Value, SwapStateError> {
        let ot = self.old_file.types.get(old_ty);
        let ct = self.cur_file.types.get(cur_ty);
        if ot.name != ct.name || ot.fields.len() != ct.fields.len() {
            return Err(SwapStateError::SchemaMismatch);
        }
        let HeapObj::Record { fields, .. } = old_val.as_heap_ref().obj() else {
            return Err(SwapStateError::SchemaMismatch);
        };
        let mut out = Vec::with_capacity(fields.len());
        for ((val, of), cf) in fields.iter().zip(&ot.fields).zip(&ct.fields) {
            if of.name != cf.name {
                return Err(SwapStateError::SchemaMismatch);
            }
            out.push(self.rehydrate_inner(of.ty, cf.ty, val, depth + 1)?);
        }
        let layout = self
            .cur_file
            .types
            .find_record_layout(cur_ty)
            .ok_or(SwapStateError::SchemaMismatch)?;
        self.dst_heap
            .construct(&self.cur_file.types, layout, out)
            .map_err(|_| SwapStateError::OutOfMemory)
    }

    fn rehydrate_choice(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
        depth: u32,
    ) -> Result<Value, SwapStateError> {
        self.verify_type_structure(old_ty, cur_ty, depth)?;
        let ot = self.old_file.types.get(old_ty);
        let ct = self.cur_file.types.get(cur_ty);
        let tag = old_val.as_tag();
        let o_case = ot
            .cases
            .get(tag as usize)
            .ok_or(SwapStateError::SchemaMismatch)?;
        let c_case = ct
            .cases
            .get(tag as usize)
            .ok_or(SwapStateError::SchemaMismatch)?;
        let mut out = Vec::with_capacity(o_case.fields.len());
        match self.old_file.types.case_shape(old_ty, tag) {
            CaseShape::Empty => {}
            CaseShape::Inline | CaseShape::Ref | CaseShape::Boxed => {
                for (idx, (of, cf)) in o_case.fields.iter().zip(&c_case.fields).enumerate() {
                    let child = self.src_heap.extract_case_field(
                        &self.old_file.types,
                        old_ty,
                        old_val,
                        tag,
                        idx as u32,
                    );
                    out.push(self.rehydrate_inner(of.ty, cf.ty, &child, depth + 1)?);
                }
            }
        }
        self.dst_heap
            .make_case(&self.cur_file.types, cur_ty, tag, out)
            .map_err(|_| SwapStateError::OutOfMemory)
    }

    fn rehydrate_capability(
        &mut self,
        old_ty: u32,
        cur_ty: u32,
        old_val: &Value,
    ) -> Result<Value, SwapStateError> {
        let ot = self.old_file.types.get(old_ty);
        let ct = self.cur_file.types.get(cur_ty);
        if ot.capability != ct.capability {
            return Err(SwapStateError::SchemaMismatch);
        }
        let cap_kind = ot.capability.ok_or(SwapStateError::SchemaMismatch)?;
        let cap = old_val.as_capability();
        if cap.kind != cap_kind {
            return Err(SwapStateError::SchemaMismatch);
        }
        match cap_kind {
            Capability::Pid => {
                let old_msg_ty = *ot
                    .parameters
                    .first()
                    .ok_or(SwapStateError::SchemaMismatch)?;
                let cur_msg_ty = *ct
                    .parameters
                    .first()
                    .ok_or(SwapStateError::SchemaMismatch)?;
                verify_message_schema_equal(
                    &self.old_file.types,
                    old_msg_ty,
                    &self.cur_file.types,
                    cur_msg_ty,
                )?;
                let pid = *cap
                    .inner
                    .downcast_ref::<ProcessPid>()
                    .ok_or(SwapStateError::SchemaMismatch)?;
                self.dst_heap
                    .alloc_capability(Capability::Pid, cur_ty, Rc::new(pid))
                    .map_err(|_| SwapStateError::OutOfMemory)
            }
            Capability::Mailbox => {
                let old_msg_ty = *ot
                    .parameters
                    .first()
                    .ok_or(SwapStateError::SchemaMismatch)?;
                let cur_msg_ty = *ct
                    .parameters
                    .first()
                    .ok_or(SwapStateError::SchemaMismatch)?;
                let mbox = cap
                    .inner
                    .downcast_ref::<MailboxHandle>()
                    .ok_or(SwapStateError::NotOwner)?;
                if mbox.scheduler_id != self.scheduler_id || mbox.owner_pid != self.owner_pid {
                    return Err(SwapStateError::NotOwner);
                }
                verify_message_schema_equal(
                    &self.old_file.types,
                    old_msg_ty,
                    &self.cur_file.types,
                    cur_msg_ty,
                )?;
                if !self
                    .retained_mailboxes
                    .iter()
                    .any(|m| m.mailbox_id == mbox.mailbox_id)
                {
                    self.retained_mailboxes.push(RetainedMailbox {
                        mailbox_id: mbox.mailbox_id,
                        old_msg_ty,
                        cur_msg_ty,
                    });
                }
                self.dst_heap
                    .alloc_capability(Capability::Mailbox, cur_ty, Rc::clone(&cap.inner))
                    .map_err(|_| SwapStateError::OutOfMemory)
            }
            Capability::Simulation => rebind_actor_for_swap(
                self.old_file,
                self.cur_file,
                self.old_actors_by_name,
                self.cur_actors_by_name,
                self.cur_external_actors,
                self.same_generation,
                self.dst_heap,
                cur_ty,
                old_val,
            )
            .map_err(|err| match err {
                ActorRebindError::SchemaMismatch => SwapStateError::SchemaMismatch,
                ActorRebindError::Untransferable => SwapStateError::UntransferableState,
                ActorRebindError::OutOfMemory => SwapStateError::OutOfMemory,
            }),
            Capability::Random => Err(SwapStateError::UntransferableState),
            Capability::Processes
            | Capability::MonitorRef
            | Capability::ProcessId
            | Capability::Args
            | Capability::Env
            | Capability::Console
            | Capability::Files
            | Capability::ReadFiles
            | Capability::Clock
            | Capability::Network
            | Capability::Sqlite
            | Capability::Command
            | Capability::SecureRandom
            | Capability::HttpServer
            | Capability::HttpListener
            | Capability::HttpExchange
            | Capability::HttpBodyReader
            | Capability::HttpBodyWriter
            | Capability::HttpSseStream
            | Capability::HttpWebSocket
            | Capability::File
            | Capability::Connection
            | Capability::Database
            | Capability::Process => self
                .dst_heap
                .alloc_capability(cap_kind, cur_ty, Rc::clone(&cap.inner))
                .map_err(|_| SwapStateError::OutOfMemory),
        }
    }

    fn verify_type_structure(
        &self,
        old_ty: u32,
        cur_ty: u32,
        depth: u32,
    ) -> Result<(), SwapStateError> {
        let mut seen = HashMap::new();
        self.verify_type_structure_inner(old_ty, cur_ty, depth, &mut seen)
    }

    fn verify_type_structure_inner(
        &self,
        old_ty: u32,
        cur_ty: u32,
        depth: u32,
        seen: &mut HashMap<(u32, u32), ()>,
    ) -> Result<(), SwapStateError> {
        if u64::from(depth) >= MO_LIMIT_SAVED_DEPTH {
            return Err(SwapStateError::UntransferableState);
        }
        if seen.contains_key(&(old_ty, cur_ty)) {
            return Ok(());
        }
        seen.insert((old_ty, cur_ty), ());

        let ot = self.old_file.types.get(old_ty);
        let ct = self.cur_file.types.get(cur_ty);
        if matches!(ot.kind, TypeKind::Function | TypeKind::Env)
            || matches!(ct.kind, TypeKind::Function | TypeKind::Env)
        {
            return Err(SwapStateError::UntransferableState);
        }
        if ot.kind != ct.kind {
            return Err(SwapStateError::SchemaMismatch);
        }
        match ot.kind {
            TypeKind::Capability => {
                if ot.capability != ct.capability {
                    return Err(SwapStateError::SchemaMismatch);
                }
                if ot.capability == Some(Capability::Random) {
                    return Err(SwapStateError::UntransferableState);
                }
                if matches!(ot.capability, Some(Capability::Pid | Capability::Mailbox)) {
                    let op = *ot
                        .parameters
                        .first()
                        .ok_or(SwapStateError::SchemaMismatch)?;
                    let cp = *ct
                        .parameters
                        .first()
                        .ok_or(SwapStateError::SchemaMismatch)?;
                    verify_message_schema_equal(
                        &self.old_file.types,
                        op,
                        &self.cur_file.types,
                        cp,
                    )?;
                }
                Ok(())
            }
            TypeKind::Record => {
                if ot.name != ct.name || ot.fields.len() != ct.fields.len() {
                    return Err(SwapStateError::SchemaMismatch);
                }
                for (of, cf) in ot.fields.iter().zip(&ct.fields) {
                    if of.name != cf.name {
                        return Err(SwapStateError::SchemaMismatch);
                    }
                    self.verify_type_structure_inner(of.ty, cf.ty, depth + 1, seen)?;
                }
                Ok(())
            }
            TypeKind::Choice => {
                if ot.name != ct.name || ot.cases.len() != ct.cases.len() {
                    return Err(SwapStateError::SchemaMismatch);
                }
                for (oc, cc) in ot.cases.iter().zip(&ct.cases) {
                    if oc.name != cc.name
                        || oc.unnamed != cc.unnamed
                        || oc.fields.len() != cc.fields.len()
                    {
                        return Err(SwapStateError::SchemaMismatch);
                    }
                    for (of, cf) in oc.fields.iter().zip(&cc.fields) {
                        if of.name != cf.name {
                            return Err(SwapStateError::SchemaMismatch);
                        }
                        self.verify_type_structure_inner(of.ty, cf.ty, depth + 1, seen)?;
                    }
                }
                Ok(())
            }
            TypeKind::Tuple | TypeKind::List | TypeKind::Set | TypeKind::Map => {
                if ot.parameters.len() != ct.parameters.len() {
                    return Err(SwapStateError::SchemaMismatch);
                }
                for (&op, &cp) in ot.parameters.iter().zip(&ct.parameters) {
                    self.verify_type_structure_inner(op, cp, depth + 1, seen)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

pub(crate) fn verify_message_schema_equal(
    old_types: &mo_bytecode::types::TypeTable,
    old_ty: u32,
    cur_types: &mo_bytecode::types::TypeTable,
    cur_ty: u32,
) -> Result<Vec<u8>, SwapStateError> {
    let mut old_schema = Vec::new();
    let mut cur_schema = Vec::new();
    write_process_schema(old_types, old_ty, &mut old_schema)
        .map_err(|_| SwapStateError::SchemaMismatch)?;
    write_process_schema(cur_types, cur_ty, &mut cur_schema)
        .map_err(|_| SwapStateError::SchemaMismatch)?;
    if old_schema != cur_schema {
        return Err(SwapStateError::SchemaMismatch);
    }
    Ok(cur_schema)
}
