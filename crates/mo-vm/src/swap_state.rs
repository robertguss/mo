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
use crate::actor_bridge::{ActorRebindError, rebind_actor_for_swap};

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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{
        BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR, Header, LayoutDef,
        LayoutKind, NO_INDEX, TypeCase, TypeDef, TypeField,
    };

    use super::*;

    type ChoiceCaseSpec<'a> = (&'a str, bool, Vec<(&'a str, u32)>);
    use crate::ActorCallReply;
    use crate::actor_bridge::make_external_actor_capability;

    struct DummyActor;

    impl ActorBackend for DummyActor {
        fn call(
            &self,
            _tool: u32,
            _tool_name: &str,
            _encoded_args: Vec<Vec<u8>>,
        ) -> ActorCallReply {
            ActorCallReply::Down
        }

        fn is_running(&self) -> bool {
            true
        }
    }

    fn base_type(kind: TypeKind) -> TypeDef {
        TypeDef {
            kind,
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
        }
    }

    fn cap_type(cap: Capability, params: Vec<u32>) -> TypeDef {
        let mut t = base_type(TypeKind::Capability);
        t.capability = Some(cap);
        t.parameters = params;
        t
    }

    struct SchemaBuilder {
        types: Vec<TypeDef>,
        layouts: Vec<LayoutDef>,
    }

    impl SchemaBuilder {
        fn new() -> Self {
            Self {
                types: Vec::new(),
                layouts: Vec::new(),
            }
        }

        fn push(&mut self, t: TypeDef) -> u32 {
            let idx = self.types.len() as u32;
            self.types.push(t);
            idx
        }

        fn tuple(&mut self, params: Vec<u32>) -> u32 {
            let mut t = base_type(TypeKind::Tuple);
            t.parameters = params.clone();
            let ty = self.push(t);
            self.layouts.push(LayoutDef {
                kind: LayoutKind::Tuple,
                ty,
                case_index: NO_INDEX,
                function: NO_INDEX,
                fields: params,
            });
            ty
        }

        fn list(&mut self, elem: u32) -> u32 {
            let mut t = base_type(TypeKind::List);
            t.parameters = vec![elem];
            self.push(t)
        }

        fn set(&mut self, elem: u32) -> u32 {
            let mut t = base_type(TypeKind::Set);
            t.parameters = vec![elem];
            self.push(t)
        }

        fn map(&mut self, k: u32, v: u32) -> u32 {
            let mut t = base_type(TypeKind::Map);
            t.parameters = vec![k, v];
            self.push(t)
        }

        fn record(&mut self, name: &str, fields: Vec<(&str, u32)>) -> u32 {
            let mut t = base_type(TypeKind::Record);
            t.name = Some(name.to_string());
            t.has_fields = !fields.is_empty();
            t.fields = fields
                .iter()
                .map(|(n, ty)| TypeField {
                    name_idx: None,
                    name: Some((*n).to_string()),
                    ty: *ty,
                })
                .collect();
            let field_tys = fields.iter().map(|(_, ty)| *ty).collect();
            let ty = self.push(t);
            self.layouts.push(LayoutDef {
                kind: LayoutKind::Record,
                ty,
                case_index: NO_INDEX,
                function: NO_INDEX,
                fields: field_tys,
            });
            ty
        }

        fn choice(&mut self, name: &str, cases: Vec<ChoiceCaseSpec<'_>>) -> u32 {
            let mut t = base_type(TypeKind::Choice);
            t.name = Some(name.to_string());
            t.cases = cases
                .iter()
                .map(|(cname, unnamed, fs)| TypeCase {
                    name_idx: 0,
                    name: (*cname).to_string(),
                    unnamed: *unnamed,
                    fields: fs
                        .iter()
                        .map(|(fnm, fty)| TypeField {
                            name_idx: None,
                            name: Some((*fnm).to_string()),
                            ty: *fty,
                        })
                        .collect(),
                })
                .collect();
            let ty = self.push(t);
            for (idx, (_, _, fs)) in cases.iter().enumerate() {
                if fs.len() >= 2 {
                    self.layouts.push(LayoutDef {
                        kind: LayoutKind::Case,
                        ty,
                        case_index: idx as u32,
                        function: NO_INDEX,
                        fields: fs.iter().map(|(_, fty)| *fty).collect(),
                    });
                }
            }
            ty
        }

        fn finish(self) -> BytecodeFile {
            let table = TypeTable::finish(self.types, self.layouts).expect("finish type table");
            BytecodeFile {
                header: Header {
                    magic: BYTECODE_MAGIC,
                    major: BYTECODE_MAJOR,
                    minor: BYTECODE_MINOR,
                    flags: BYTECODE_FLAGS_NONE,
                    checksum: 0,
                },
                program_checksum: 0,
                strings: Vec::new(),
                types: table,
                constants: Vec::new(),
                globals: Vec::new(),
                init: Vec::new(),
                functions: Vec::new(),
                code_offsets: Vec::new(),
                modules: Vec::new(),
                files: Vec::new(),
                debug: Vec::new(),
                services: Vec::new(),
            }
        }
    }

    struct RichTypes {
        int: u32,
        text: u32,
        console: u32,
        random: u32,
        func: u32,
        env: u32,
        pid_int: u32,
        pid_text: u32,
        mbox_int: u32,
        sim: u32,
        tuple_cap: u32,
        list_cap: u32,
        set_pid: u32,
        map_cap: u32,
        record_cap: u32,
        choice_cap: u32,
        alt_tuple: u32,
        alt_record_name: u32,
        alt_record_field: u32,
        alt_choice_case: u32,
        alt_choice_unnamed: u32,
        alt_choice_field: u32,
    }

    fn build_rich_file() -> (BytecodeFile, RichTypes) {
        let mut b = SchemaBuilder::new();
        let int = b.push(base_type(TypeKind::Int));
        let text = b.push(base_type(TypeKind::Text));
        let console = b.push(cap_type(Capability::Console, Vec::new()));
        let random = b.push(cap_type(Capability::Random, Vec::new()));
        let func = b.push(base_type(TypeKind::Function));
        let env = b.push(base_type(TypeKind::Env));
        let pid_int = b.push(cap_type(Capability::Pid, vec![int]));
        let pid_text = b.push(cap_type(Capability::Pid, vec![text]));
        let mbox_int = b.push(cap_type(Capability::Mailbox, vec![int]));
        let sim = b.push(cap_type(Capability::Simulation, Vec::new()));
        let tuple_cap = b.tuple(vec![int, console]);
        let list_cap = b.list(console);
        let set_pid = b.set(int);
        let map_cap = b.map(text, console);
        let record_cap = b.record(
            "State",
            vec![
                ("pid", pid_int),
                ("mbox", mbox_int),
                ("mbox_dup", mbox_int),
                ("console", console),
                ("actor", sim),
                ("pair", tuple_cap),
                ("list", list_cap),
                ("map", map_cap),
            ],
        );
        let choice_cap = b.choice(
            "Event",
            vec![
                ("Empty", false, Vec::new()),
                ("Single", true, vec![("", console)]),
                ("Boxed", false, vec![("a", int), ("b", console)]),
            ],
        );
        let alt_tuple = b.tuple(vec![int, console, int]);
        let alt_record_name = b.record("Other", vec![("c", console)]);
        let alt_record_field = b.record("State", vec![("wrong", console)]);
        let alt_choice_case = b.choice("Event", vec![("Wrong", false, Vec::new())]);
        let alt_choice_unnamed = b.choice(
            "Event",
            vec![
                ("Empty", true, Vec::new()),
                ("Single", true, vec![("", console)]),
                ("Boxed", false, vec![("a", int), ("b", console)]),
            ],
        );
        let alt_choice_field = b.choice(
            "Event",
            vec![
                ("Empty", false, Vec::new()),
                ("Single", true, vec![("", console)]),
                ("Boxed", false, vec![("x", int), ("b", console)]),
            ],
        );
        (
            b.finish(),
            RichTypes {
                int,
                text,
                console,
                random,
                func,
                env,
                pid_int,
                pid_text,
                mbox_int,
                sim,
                tuple_cap,
                list_cap,
                set_pid,
                map_cap,
                record_cap,
                choice_cap,
                alt_tuple,
                alt_record_name,
                alt_record_field,
                alt_choice_case,
                alt_choice_unnamed,
                alt_choice_field,
            },
        )
    }

    #[test]
    fn rehydrate_containers_capabilities_and_actor_rebinding_succeeds() {
        let (old_file, ot) = build_rich_file();
        let (cur_file, ct) = build_rich_file();
        let src_heap = Heap::new(4 * 1024 * 1024);
        let dst_heap = Heap::new(4 * 1024 * 1024);

        let old_actor_backend: Arc<dyn ActorBackend> = Arc::new(DummyActor);
        let cur_actor_backend: Arc<dyn ActorBackend> = Arc::new(DummyActor);
        let mut old_actors = HashMap::new();
        old_actors.insert("Worker".to_string(), 0);
        let mut cur_actors = HashMap::new();
        cur_actors.insert("Worker".to_string(), 1);
        let mut cur_external = HashMap::new();
        cur_external.insert(1, Arc::clone(&cur_actor_backend));

        let console_val = src_heap
            .alloc_capability(Capability::Console, ot.console, Rc::new(1u32))
            .expect("console");
        let pid_val = src_heap
            .alloc_capability(
                Capability::Pid,
                ot.pid_int,
                Rc::new(ProcessPid {
                    scheduler_id: 9,
                    owner_pid: 42,
                    mailbox_id: 7,
                }),
            )
            .expect("pid");
        let mbox_val = src_heap
            .alloc_capability(
                Capability::Mailbox,
                ot.mbox_int,
                Rc::new(MailboxHandle {
                    scheduler_id: 9,
                    owner_pid: 11,
                    mailbox_id: 55,
                    closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    on_drop: Rc::new(RefCell::new(Vec::new())),
                }),
            )
            .expect("mbox");
        let actor_val =
            make_external_actor_capability(&src_heap, ot.sim, 0, old_actor_backend).expect("actor");
        let pair_layout = old_file
            .types
            .find_tuple_layout(ot.tuple_cap)
            .expect("tuple layout");
        let pair_val = src_heap
            .construct(
                &old_file.types,
                pair_layout,
                vec![Value::Int(7), console_val.clone()],
            )
            .expect("tuple");
        let list_val = src_heap
            .alloc_list(VecDeque::from([console_val.clone()]))
            .expect("list");
        let mut raw_map = MoMap::new(ot.text, ot.console);
        let k = src_heap.alloc_text("k".into()).expect("key");
        raw_map
            .set(&old_file.types, &src_heap, k, console_val.clone())
            .expect("map set");
        let map_val = src_heap.alloc_map(raw_map).expect("map");
        let rec_layout = old_file
            .types
            .find_record_layout(ot.record_cap)
            .expect("record layout");
        let rec_val = src_heap
            .construct(
                &old_file.types,
                rec_layout,
                vec![
                    pid_val,
                    mbox_val.clone(),
                    mbox_val,
                    console_val.clone(),
                    actor_val,
                    pair_val,
                    list_val,
                    map_val.clone(),
                ],
            )
            .expect("record");

        let mut ctx = SwapStateCtx::new(
            &old_file,
            &cur_file,
            &old_actors,
            &cur_actors,
            &cur_external,
            false,
            9,
            11,
            &src_heap,
            &dst_heap,
        );
        let migrated_map = ctx
            .rehydrate(ot.map_cap, ct.map_cap, &map_val)
            .expect("rehydrate map");
        assert_eq!(migrated_map.as_map().len(), 1);
        let migrated = ctx
            .rehydrate(ot.record_cap, ct.record_cap, &rec_val)
            .expect("rehydrate full record");
        assert!(matches!(
            migrated.as_heap_ref().obj(),
            HeapObj::Record { .. }
        ));
        assert_eq!(ctx.retained_mailboxes.len(), 1);
        assert_eq!(ctx.retained_mailboxes[0].mailbox_id, 55);

        let empty_ch = src_heap
            .make_case(&old_file.types, ot.choice_cap, 0, Vec::new())
            .expect("empty choice");
        let single_ch = src_heap
            .make_case(&old_file.types, ot.choice_cap, 1, vec![console_val.clone()])
            .expect("single choice");
        let boxed_ch = src_heap
            .make_case(
                &old_file.types,
                ot.choice_cap,
                2,
                vec![Value::Int(5), console_val],
            )
            .expect("boxed choice");
        assert_eq!(
            ctx.rehydrate(ot.choice_cap, ct.choice_cap, &empty_ch)
                .expect("empty")
                .as_tag(),
            0
        );
        assert_eq!(
            ctx.rehydrate(ot.choice_cap, ct.choice_cap, &single_ch)
                .expect("single")
                .as_tag(),
            1
        );
        assert_eq!(
            ctx.rehydrate(ot.choice_cap, ct.choice_cap, &boxed_ch)
                .expect("boxed")
                .as_tag(),
            2
        );

        let mut raw_set = MoSet::new(ot.int);
        raw_set
            .add(&old_file.types, &src_heap, Value::Int(10))
            .expect("set add");
        let set_val = src_heap.alloc_set(raw_set).expect("set");
        let migrated_set = ctx
            .rehydrate(ot.set_pid, ct.set_pid, &set_val)
            .expect("rehydrate pure set");
        assert_eq!(migrated_set.as_set().len(), 1);
    }

    #[test]
    fn rehydrate_rejects_untransferable_not_owner_schema_mismatch_and_oom() {
        let (old_file, ot) = build_rich_file();
        let (cur_file, ct) = build_rich_file();
        let src_heap = Heap::new(4 * 1024 * 1024);
        let dst_heap = Heap::new(4 * 1024 * 1024);
        let empty_actors = HashMap::new();
        let empty_ext = HashMap::new();

        let console_val = src_heap
            .alloc_capability(Capability::Console, ot.console, Rc::new(1u32))
            .expect("console");
        let random_val = src_heap
            .alloc_capability(Capability::Random, ot.random, Rc::new(1u32))
            .expect("random");
        let foreign_mbox = src_heap
            .alloc_capability(
                Capability::Mailbox,
                ot.mbox_int,
                Rc::new(MailboxHandle {
                    scheduler_id: 9,
                    owner_pid: 999,
                    mailbox_id: 1,
                    closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    on_drop: Rc::new(RefCell::new(Vec::new())),
                }),
            )
            .expect("foreign mbox");
        let pid_val = src_heap
            .alloc_capability(
                Capability::Pid,
                ot.pid_int,
                Rc::new(ProcessPid {
                    scheduler_id: 9,
                    owner_pid: 42,
                    mailbox_id: 7,
                }),
            )
            .expect("pid");

        let mut ctx = SwapStateCtx::new(
            &old_file,
            &cur_file,
            &empty_actors,
            &empty_actors,
            &empty_ext,
            false,
            9,
            11,
            &src_heap,
            &dst_heap,
        );

        assert_eq!(
            ctx.rehydrate(ot.func, ct.func, &Value::Unit).err(),
            Some(SwapStateError::UntransferableState)
        );
        assert_eq!(
            ctx.rehydrate(ot.env, ct.env, &Value::Unit).err(),
            Some(SwapStateError::UntransferableState)
        );
        assert_eq!(
            ctx.rehydrate(ot.random, ct.random, &random_val).err(),
            Some(SwapStateError::UntransferableState)
        );
        assert_eq!(
            ctx.rehydrate(ot.mbox_int, ct.mbox_int, &foreign_mbox).err(),
            Some(SwapStateError::NotOwner)
        );
        assert_eq!(
            ctx.rehydrate(ot.console, ct.int, &console_val).err(),
            Some(SwapStateError::SchemaMismatch)
        );
        assert_eq!(
            ctx.rehydrate(ot.console, ct.random, &console_val).err(),
            Some(SwapStateError::SchemaMismatch)
        );
        assert_eq!(
            ctx.rehydrate(ot.pid_int, ct.pid_text, &pid_val).err(),
            Some(SwapStateError::SchemaMismatch)
        );
        assert_eq!(
            ctx.rehydrate(ot.int, ct.text, &Value::Int(1)).err(),
            Some(SwapStateError::SchemaMismatch)
        );

        let pair_layout = old_file
            .types
            .find_tuple_layout(ot.tuple_cap)
            .expect("tuple");
        let pair_val = src_heap
            .construct(
                &old_file.types,
                pair_layout,
                vec![Value::Int(1), console_val.clone()],
            )
            .expect("pair");
        assert_eq!(
            ctx.rehydrate(ot.tuple_cap, ct.alt_tuple, &pair_val).err(),
            Some(SwapStateError::SchemaMismatch)
        );
        assert_eq!(
            ctx.rehydrate(ot.record_cap, ct.alt_record_name, &pair_val)
                .err(),
            Some(SwapStateError::SchemaMismatch)
        );
        assert_eq!(
            ctx.rehydrate(ot.record_cap, ct.alt_record_field, &pair_val)
                .err(),
            Some(SwapStateError::SchemaMismatch)
        );

        let empty_ch = src_heap
            .make_case(&old_file.types, ot.choice_cap, 0, Vec::new())
            .expect("choice");
        assert_eq!(
            ctx.rehydrate(ot.choice_cap, ct.alt_choice_case, &empty_ch)
                .err(),
            Some(SwapStateError::SchemaMismatch)
        );
        assert_eq!(
            ctx.rehydrate(ot.choice_cap, ct.alt_choice_unnamed, &empty_ch)
                .err(),
            Some(SwapStateError::SchemaMismatch)
        );
        assert_eq!(
            ctx.rehydrate(ot.choice_cap, ct.alt_choice_field, &empty_ch)
                .err(),
            Some(SwapStateError::SchemaMismatch)
        );

        let bad_list = src_heap
            .alloc_list(VecDeque::from([random_val]))
            .expect("list random");
        assert_eq!(
            ctx.rehydrate(ot.list_cap, ct.list_cap, &bad_list).err(),
            Some(SwapStateError::SchemaMismatch)
        );

        assert_eq!(
            ctx.rehydrate_inner(
                ot.console,
                ct.console,
                &console_val,
                MO_LIMIT_SAVED_DEPTH as u32
            )
            .err(),
            Some(SwapStateError::UntransferableState)
        );

        let tiny_heap = Heap::new(16);
        let mut oom_ctx = SwapStateCtx::new(
            &old_file,
            &cur_file,
            &empty_actors,
            &empty_actors,
            &empty_ext,
            true,
            9,
            11,
            &src_heap,
            &tiny_heap,
        );
        let big_text = src_heap.alloc_text("x".repeat(4096)).expect("big text");
        assert_eq!(
            oom_ctx.rehydrate(ot.text, ct.text, &big_text).err(),
            Some(SwapStateError::OutOfMemory)
        );
    }
}
