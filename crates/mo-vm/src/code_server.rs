use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use mo_bytecode::{BytecodeFile, FunctionKind, OPCODE_MASK, OPCODE_VARIABLE_SHIFT};
use mo_def::Opcode;
use mo_heap::{HeapObj, Value};

use crate::decode::DecodedCache;
use crate::{ActorBackend, Image};

pub(crate) enum ImageSlot<'a> {
    Borrowed(&'a Image),
    Owned(Rc<Image>),
}

impl<'a> ImageSlot<'a> {
    pub(crate) fn as_image(&self) -> &Image {
        match self {
            Self::Borrowed(img) => img,
            Self::Owned(img) => img,
        }
    }

    pub(crate) fn clone_slot(&self) -> Self {
        match self {
            Self::Borrowed(img) => Self::Borrowed(img),
            Self::Owned(img) => Self::Owned(Rc::clone(img)),
        }
    }
}

pub(crate) struct SharedCodeGen {
    pub(crate) id: u64,
    pub(crate) file: Arc<BytecodeFile>,
    pub(crate) decoded: Arc<DecodedCache>,
    #[cfg(feature = "jit")]
    native: crate::jit_runtime::NativeCode,
    pub(crate) main_fn: Option<u32>,
    pub(crate) fn_by_name: Arc<HashMap<String, u32>>,
    pub(crate) actors_by_name: Arc<HashMap<String, u32>>,
    pub(crate) external_actors: Arc<HashMap<u32, Arc<dyn ActorBackend>>>,
}

impl SharedCodeGen {
    pub(crate) fn from_generation(slot: &CodeGeneration<'_>) -> Arc<Self> {
        let img = slot.image.as_image();
        Arc::new(Self {
            id: slot.id,
            file: img.shared_file(),
            decoded: img.shared_decoded(),
            #[cfg(feature = "jit")]
            native: Arc::clone(&img.native),
            main_fn: slot.main_fn,
            fn_by_name: Arc::new(slot.fn_by_name.clone()),
            actors_by_name: Arc::new(slot.actors_by_name.clone()),
            external_actors: Arc::new(slot.external_actors.clone()),
        })
    }
}

pub(crate) struct CodeGeneration<'a> {
    pub(crate) id: u64,
    pub(crate) image: ImageSlot<'a>,
    pub(crate) main_fn: Option<u32>,
    pub(crate) fn_by_name: HashMap<String, u32>,
    pub(crate) actors_by_name: HashMap<String, u32>,
    pub(crate) external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
}

impl<'a> CodeGeneration<'a> {
    pub(crate) fn borrowed(
        id: u64,
        image: &'a Image,
        main_fn: Option<u32>,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    ) -> Self {
        let fn_by_name = index_top_level_functions(image.file());
        Self {
            id,
            image: ImageSlot::Borrowed(image),
            main_fn,
            fn_by_name,
            actors_by_name,
            external_actors,
        }
    }

    pub(crate) fn owned(
        id: u64,
        image: Image,
        main_fn: Option<u32>,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    ) -> Self {
        let fn_by_name = index_top_level_functions(image.file());
        Self {
            id,
            image: ImageSlot::Owned(Rc::new(image)),
            main_fn,
            fn_by_name,
            actors_by_name,
            external_actors,
        }
    }

    pub(crate) fn from_shared(shared: &SharedCodeGen, image: Image) -> Self {
        #[cfg(feature = "jit")]
        let image = Image {
            native: Arc::clone(&shared.native),
            ..image
        };
        Self {
            id: shared.id,
            image: ImageSlot::Owned(Rc::new(image)),
            main_fn: shared.main_fn,
            fn_by_name: (*shared.fn_by_name).clone(),
            actors_by_name: (*shared.actors_by_name).clone(),
            external_actors: (*shared.external_actors).clone(),
        }
    }

    pub(crate) fn clone_shallow(&self) -> Self {
        Self {
            id: self.id,
            image: self.image.clone_slot(),
            main_fn: self.main_fn,
            fn_by_name: self.fn_by_name.clone(),
            actors_by_name: self.actors_by_name.clone(),
            external_actors: self.external_actors.clone(),
        }
    }

    pub(crate) fn image(&self) -> &Image {
        self.image.as_image()
    }

    pub(crate) fn file(&self) -> &BytecodeFile {
        self.image.as_image().file()
    }
}

#[derive(Default)]
pub(crate) struct CodeServer<'a> {
    current: Option<CodeGeneration<'a>>,
    old: Option<CodeGeneration<'a>>,
}

impl<'a> CodeServer<'a> {
    pub(crate) fn single(image: &'a Image) -> Self {
        Self {
            current: Some(CodeGeneration::borrowed(
                1,
                image,
                image.find_main_entry(),
                HashMap::new(),
                HashMap::new(),
            )),
            old: None,
        }
    }

    pub(crate) fn new_upgradable(
        image: Image,
        main_fn: u32,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    ) -> Self {
        Self {
            current: Some(CodeGeneration::owned(
                1,
                image,
                Some(main_fn),
                actors_by_name,
                external_actors,
            )),
            old: None,
        }
    }

    pub(crate) fn from_generations(
        current: CodeGeneration<'a>,
        old: Option<CodeGeneration<'a>>,
    ) -> Self {
        Self {
            current: Some(current),
            old,
        }
    }

    pub(crate) fn current_id(&self) -> u64 {
        self.current().id
    }

    pub(crate) fn current(&self) -> &CodeGeneration<'a> {
        let Some(current) = &self.current else {
            unreachable!("code server in use without its current generation")
        };
        current
    }

    pub(crate) fn old(&self) -> Option<&CodeGeneration<'a>> {
        self.old.as_ref()
    }

    pub(crate) fn has_old(&self) -> bool {
        self.old.is_some()
    }

    pub(crate) fn get(&self, gen_id: u64) -> Option<&CodeGeneration<'a>> {
        if self.current_id() == gen_id {
            Some(self.current())
        } else if let Some(ref old) = self.old
            && old.id == gen_id
        {
            Some(old)
        } else {
            None
        }
    }

    pub(crate) fn image_for(&self, gen_id: u64) -> &Image {
        self.get(gen_id).unwrap_or_else(|| self.current()).image()
    }

    pub(crate) fn file_for(&self, gen_id: u64) -> &BytecodeFile {
        self.image_for(gen_id).file()
    }

    pub(crate) fn promote(&mut self, new_gen: CodeGeneration<'a>) {
        debug_assert!(self.old.is_none());
        debug_assert_eq!(new_gen.id, self.current_id() + 1);
        self.old = self.current.replace(new_gen);
    }

    pub(crate) fn replace_slots(
        &mut self,
        current: CodeGeneration<'a>,
        old: Option<CodeGeneration<'a>>,
    ) {
        self.current = Some(current);
        self.old = old;
    }

    pub(crate) fn reclaim_old(&mut self) -> bool {
        self.old.take().is_some()
    }
}

pub(crate) fn index_top_level_functions(file: &BytecodeFile) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    for (idx, func) in file.functions.iter().enumerate() {
        if func.kind == FunctionKind::Function {
            map.insert(file.function_name(idx as u32).to_string(), idx as u32);
        }
    }
    map
}

pub(crate) fn resolve_swap_entry_name(file: &BytecodeFile, closure_val: &Value) -> Option<String> {
    let Value::Ref(r) = closure_val else {
        return None;
    };
    let HeapObj::Closure {
        function, captures, ..
    } = r.obj()
    else {
        return None;
    };
    if !captures.is_empty() {
        return None;
    }
    let fn_def = file.functions.get(*function as usize)?;
    if fn_def.kind == FunctionKind::Function {
        return Some(file.function_name(*function).to_string());
    }
    if fn_def.kind != FunctionKind::Closure
        || fn_def.parameters.len() != 2
        || !fn_def.capture_types.is_empty()
    {
        return None;
    }
    extract_forwarding_callee(file, fn_def)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegOrigin {
    Unknown,
    Param(u32),
    CallResult(u32),
}

fn extract_forwarding_callee(
    file: &BytecodeFile,
    fn_def: &mo_bytecode::FunctionDef,
) -> Option<String> {
    let mut regs = vec![RegOrigin::Unknown; fn_def.register_types.len()];
    if regs.len() < 2 {
        return None;
    }
    regs[0] = RegOrigin::Param(0);
    regs[1] = RegOrigin::Param(1);

    let code = &fn_def.code;
    let mut pc = 0usize;
    let mut pending_callee: Option<u32> = None;

    while pc < code.len() {
        let head = code[pc];
        let info = Opcode::find(head & OPCODE_MASK)?;
        let fixed = usize::from(info.fixed_count);
        let variable = usize::from((head >> OPCODE_VARIABLE_SHIFT) as u16);
        let end = pc + 1 + fixed + variable;
        if end > code.len() {
            return None;
        }
        let a = &code[pc + 1..end];
        match info.opcode {
            Opcode::Drop | Opcode::Clear => {}
            Opcode::Move | Opcode::Dup => {
                let dst = *a.first()? as usize;
                let src = *a.get(1)? as usize;
                regs[dst] = *regs.get(src)?;
            }
            Opcode::TailCall => {
                if pending_callee.is_some() || variable != 2 {
                    return None;
                }
                let callee = *a.first()?;
                let arg0 = *a.get(1)? as usize;
                let arg1 = *a.get(2)? as usize;
                if *regs.get(arg0)? != RegOrigin::Param(0)
                    || *regs.get(arg1)? != RegOrigin::Param(1)
                {
                    return None;
                }
                let target = file.functions.get(callee as usize)?;
                if target.kind != FunctionKind::Function || target.parameters.len() != 2 {
                    return None;
                }
                if end != code.len() {
                    return None;
                }
                return Some(file.function_name(callee).to_string());
            }
            Opcode::Call => {
                if pending_callee.is_some() || variable != 2 {
                    return None;
                }
                let dst = *a.first()? as usize;
                let callee = *a.get(1)?;
                let arg0 = *a.get(2)? as usize;
                let arg1 = *a.get(3)? as usize;
                if *regs.get(arg0)? != RegOrigin::Param(0)
                    || *regs.get(arg1)? != RegOrigin::Param(1)
                {
                    return None;
                }
                let target = file.functions.get(callee as usize)?;
                if target.kind != FunctionKind::Function || target.parameters.len() != 2 {
                    return None;
                }
                regs[dst] = RegOrigin::CallResult(callee);
                pending_callee = Some(callee);
            }
            Opcode::Ret => {
                let ret_reg = *a.first()? as usize;
                let callee = pending_callee?;
                if *regs.get(ret_reg)? != RegOrigin::CallResult(callee) || end != code.len() {
                    return None;
                }
                return Some(file.function_name(callee).to_string());
            }
            _ => return None,
        }
        pc = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;
    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{
        BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR, BytecodeFile, Header,
    };

    fn dummy_image() -> Image {
        let file = BytecodeFile {
            header: Header {
                magic: BYTECODE_MAGIC,
                major: BYTECODE_MAJOR,
                minor: BYTECODE_MINOR,
                flags: BYTECODE_FLAGS_NONE,
                checksum: 0,
            },
            program_checksum: 0,
            strings: Vec::new(),
            types: TypeTable::from_raw(Vec::new(), Vec::new()),
            constants: Vec::new(),
            globals: Vec::new(),
            init: Vec::new(),
            functions: Vec::new(),
            code_offsets: Vec::new(),
            modules: Vec::new(),
            files: Vec::new(),
            debug: Vec::new(),
            services: Vec::new(),
        };
        Image::init(file, Limits::default()).expect("dummy image")
    }

    #[cfg(feature = "jit")]
    #[test]
    fn native_generation_is_reclaimed_after_scheduler_handoff_and_worker_release() {
        if !crate::Engine::Jit.is_available() {
            return;
        }
        let limits = Limits::default();
        let mut image = Image::init(crate::tests::countdown_file(), limits).unwrap();
        let actor = std::thread::scope(|scope| {
            image
                .start_service_engine(crate::Engine::Jit, scope)
                .unwrap();
            image.shared_program().instantiate(limits, 100).unwrap()
        });
        let native = actor.native_for(actor.engine()).unwrap();
        assert!(native.can_enter(0));
        assert!(native.code_bytes() > 0);
        assert!(std::ptr::eq(
            native,
            image.native_for(image.engine()).unwrap()
        ));
        let cache = Arc::downgrade(&image.native);
        let mut single = CodeServer::new_upgradable(image, 0, HashMap::new(), HashMap::new());
        let mut multicore = std::mem::take(&mut single);
        let worker = SharedCodeGen::from_generation(multicore.current());
        multicore.promote(CodeGeneration::owned(
            2,
            dummy_image(),
            None,
            HashMap::new(),
            HashMap::new(),
        ));
        assert!(cache.upgrade().is_some());
        assert!(multicore.reclaim_old());
        assert!(cache.upgrade().is_some());
        drop(worker);
        assert!(cache.upgrade().is_some());
        drop(actor);
        assert!(cache.upgrade().is_none());
    }

    #[test]
    fn two_version_promotion_lookup_and_reclamation() {
        let mut server =
            CodeServer::new_upgradable(dummy_image(), 0, HashMap::new(), HashMap::new());
        assert_eq!(server.current_id(), 1);
        assert!(!server.has_old());
        assert!(server.get(1).is_some());
        assert!(server.get(2).is_none());

        let gen2 = CodeGeneration::owned(2, dummy_image(), Some(0), HashMap::new(), HashMap::new());
        server.promote(gen2);
        assert_eq!(server.current_id(), 2);
        assert!(server.has_old());
        assert_eq!(server.old().map(|g| g.id), Some(1));
        assert!(server.get(1).is_some());
        assert!(server.get(2).is_some());

        assert!(server.reclaim_old());
        assert!(!server.has_old());
        assert!(!server.reclaim_old());
        assert!(server.get(1).is_none());
        assert!(server.get(2).is_some());

        let gen3 = CodeGeneration::owned(3, dummy_image(), Some(0), HashMap::new(), HashMap::new());
        server.promote(gen3);
        assert_eq!(server.current_id(), 3);
        assert_eq!(server.old().map(|g| g.id), Some(2));
        assert!(server.get(1).is_none());
        assert!(server.get(2).is_some());
        assert!(server.get(3).is_some());
    }
}
