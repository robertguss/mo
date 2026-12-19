#![forbid(unsafe_code)]

use std::sync::Arc;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{
    AnchorExpectation, BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
    BytecodeFile, ConstantDef, ConstantValue, DebugEntry, FunctionDef, FunctionKind, Header,
    ModuleDef, NO_INDEX, ParamOwnership, ParameterDef, TypeDef, TypeKind, VerifiedBytecode,
};
use mo_def::Opcode;
use mo_def::limits::{
    MO_LIMIT_JIT_CALL_THRESHOLD, MO_LIMIT_JIT_FUNCTIONS, MO_LIMIT_JIT_LOOP_THRESHOLD,
};

use crate::{CompiledJitImage, JitError, host_supports_jit};

fn op(code: Opcode, variable: u32, operands: &[u32]) -> Vec<u32> {
    [
        &[(variable << mo_bytecode::OPCODE_VARIABLE_SHIFT) | u32::from(code.number())],
        operands,
    ]
    .concat()
}

fn scalar_type(kind: TypeKind) -> TypeDef {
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

fn empty_debug() -> DebugEntry {
    DebugEntry {
        spans: Vec::new(),
        names: Vec::new(),
        text: NO_INDEX,
        file: NO_INDEX,
        start: 0,
        end: 0,
        subject: NO_INDEX,
        expectation: AnchorExpectation::NotAnchor,
        lines: Vec::new(),
    }
}

fn build_two_fn_and_init_file() -> VerifiedBytecode {
    let types = TypeTable::finish(
        vec![
            scalar_type(TypeKind::Int),
            scalar_type(TypeKind::Bool),
            scalar_type(TypeKind::Unit),
        ],
        Vec::new(),
    )
    .expect("type table");
    let param = ParameterDef {
        ty: 0,
        ownership: ParamOwnership::Owned,
    };
    let caller = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![param; 2],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 0],
        code: [op(Opcode::Call, 2, &[2, 1, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
    };
    let callee = FunctionDef {
        name: 2,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![param; 2],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 0],
        code: [op(Opcode::AddInt, 0, &[2, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
    };
    let loop_head = 6u32;
    let body_pc = 14u32;
    let exit_pc = 22u32;
    let looper = FunctionDef {
        name: 3,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![param],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 1, 0],
        code: [
            op(Opcode::Const, 0, &[1, 0]),
            op(Opcode::Const, 0, &[3, 1]),
            op(Opcode::LtInt, 0, &[2, 1, 0]),
            op(Opcode::Branch, 0, &[2, body_pc, exit_pc]),
            op(Opcode::Clear, 0, &[2]),
            op(Opcode::AddInt, 0, &[1, 1, 3]),
            op(Opcode::Jump, 0, &[loop_head]),
            op(Opcode::Ret, 0, &[1]),
        ]
        .concat(),
    };
    let spec_fn = FunctionDef {
        name: 4,
        module: 0,
        kind: FunctionKind::Test,
        spec_code: true,
        parameters: Vec::new(),
        result_type: 2,
        capture_types: Vec::new(),
        register_types: vec![2],
        code: [op(Opcode::Const, 0, &[0, 2]), op(Opcode::Ret, 0, &[0])].concat(),
    };
    let raw = BytecodeFile {
        header: Header {
            magic: BYTECODE_MAGIC,
            major: BYTECODE_MAJOR,
            minor: BYTECODE_MINOR,
            flags: BYTECODE_FLAGS_NONE,
            checksum: 0,
        },
        program_checksum: 0,
        strings: vec![
            "Main".into(),
            "Main.caller".into(),
            "Main.callee".into(),
            "Main.looper".into(),
            "Main.spec".into(),
        ],
        types,
        constants: vec![
            ConstantDef {
                ty: 0,
                value: ConstantValue::Immediate64(0i64.to_le_bytes()),
            },
            ConstantDef {
                ty: 0,
                value: ConstantValue::Immediate64(1i64.to_le_bytes()),
            },
            ConstantDef {
                ty: 2,
                value: ConstantValue::Immediate64([0u8; 8]),
            },
        ],
        globals: Vec::new(),
        init: Vec::new(),
        functions: vec![caller, callee, looper, spec_fn],
        code_offsets: Vec::new(),
        modules: vec![ModuleDef {
            name: 0,
            capability_mask: 0,
            types: Vec::new(),
            functions: vec![0, 1, 2, 3],
            globals: Vec::new(),
        }],
        files: Vec::new(),
        debug: vec![empty_debug(); 4],
        services: Vec::new(),
    };
    mo_bytecode::verify_file(&raw).expect("verified test bytecode")
}

#[test]
fn lazy_image_starts_uncompiled_and_promotes_at_thresholds() {
    if !host_supports_jit() {
        return;
    }
    let file = build_two_fn_and_init_file();
    let jit = CompiledJitImage::new_lazy(file).expect("lazy jit");
    assert!(jit.is_lazy());
    assert_eq!(jit.compiled_functions(), 0);
    assert_eq!(jit.code_bytes(), 0);
    assert!(!jit.can_enter(0));
    assert!(!jit.can_enter(1));
    assert!(!jit.can_enter(2));
    assert!(!jit.can_enter(3));

    for _ in 0..(MO_LIMIT_JIT_CALL_THRESHOLD - 1) {
        assert!(!jit.record_call(1));
        assert!(!jit.record_call(3));
    }
    assert_eq!(jit.compiled_functions(), 0);
    assert!(!jit.record_call(3));
    assert!(jit.record_call(1));
    assert!(jit.can_enter(1));
    assert_eq!(jit.compiled_functions(), 1);
    assert!(jit.code_bytes() > 0);
    assert!(!jit.can_enter(0));

    for _ in 0..(MO_LIMIT_JIT_LOOP_THRESHOLD - 1) {
        assert!(!jit.record_backedge(2));
    }
    assert!(jit.record_backedge(2));
    assert!(jit.can_enter(2));
    assert_eq!(jit.compiled_functions(), 2);
}

#[test]
fn cross_batch_lazy_imports_and_concurrent_compile_dedup() {
    if !host_supports_jit() {
        return;
    }
    let file = build_two_fn_and_init_file();
    let jit = Arc::new(CompiledJitImage::new_lazy(file).expect("lazy jit"));
    assert!(jit.compile_hot(1));
    assert!(jit.can_enter(1));
    assert_eq!(jit.compiled_functions(), 1);

    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let shared = Arc::clone(&jit);
                scope.spawn(move || shared.compile_hot(0))
            })
            .collect();
        for handle in handles {
            assert!(handle.join().expect("thread join"));
        }
    });
    assert!(jit.can_enter(0));
    assert_eq!(jit.compiled_functions(), 2);
    assert!(jit.code_bytes() > 0);
}

#[test]
fn eager_enforces_function_limit_and_repeated_drop_reclaims_cleanly() {
    if !host_supports_jit() {
        return;
    }
    let file = build_two_fn_and_init_file();
    for _ in 0..16 {
        let eager = CompiledJitImage::compile(&file).expect("eager compile");
        assert!(!eager.is_lazy());
        assert!(eager.can_enter(0));
        assert!(eager.can_enter(1));
        assert!(eager.can_enter(2));
        assert!(!eager.can_enter(3));
        assert!(eager.code_bytes() > 0);
        drop(eager);
    }

    let count = (MO_LIMIT_JIT_FUNCTIONS as usize) + 1;
    let types = TypeTable::finish(vec![scalar_type(TypeKind::Int)], Vec::new()).expect("types");
    let param = ParameterDef {
        ty: 0,
        ownership: ParamOwnership::Owned,
    };
    let mut strings = vec!["Main".to_string()];
    let mut functions = Vec::with_capacity(count);
    for i in 0..count {
        strings.push(format!("Main.f{i}"));
        functions.push(FunctionDef {
            name: (i + 1) as u32,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![param; 2],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0, 0],
            code: [op(Opcode::AddInt, 0, &[2, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
        });
    }
    let raw = BytecodeFile {
        header: Header {
            magic: BYTECODE_MAGIC,
            major: BYTECODE_MAJOR,
            minor: BYTECODE_MINOR,
            flags: BYTECODE_FLAGS_NONE,
            checksum: 0,
        },
        program_checksum: 0,
        strings,
        types,
        constants: Vec::new(),
        globals: Vec::new(),
        init: Vec::new(),
        functions,
        code_offsets: Vec::new(),
        modules: vec![ModuleDef {
            name: 0,
            capability_mask: 0,
            types: Vec::new(),
            functions: (0..count as u32).collect(),
            globals: Vec::new(),
        }],
        files: Vec::new(),
        debug: vec![empty_debug(); count],
        services: Vec::new(),
    };
    let verified = mo_bytecode::verify_file(&raw).expect("verify");
    assert!(matches!(
        CompiledJitImage::compile(&verified),
        Err(JitError::TooManyFunctions(n)) if n == count
    ));
}

#[test]
fn bounded_memory_enforces_page_rounded_budget_and_tracks_aborted_allocs() {
    use cranelift_jit::{BranchProtection, JITMemoryKind};

    let page = crate::memory::page_size_bytes();
    let exec = crate::Executable::with_budget(page * 2);
    let mut handle = exec.memory_handle();

    assert!(handle.allocate(128, 16, JITMemoryKind::Executable).is_ok());
    assert_eq!(exec.allocated_bytes(), page);

    assert!(handle.finalize(BranchProtection::None).is_ok());
    assert_eq!(exec.allocated_bytes(), page);

    assert!(handle.allocate(128, 16, JITMemoryKind::Executable).is_ok());
    assert_eq!(exec.allocated_bytes(), page * 2);

    let err = handle.allocate(128, 16, JITMemoryKind::ReadOnly);
    assert!(err.is_err());
    assert_eq!(exec.allocated_bytes(), page * 2);
    drop(handle);
    assert_eq!(exec.allocated_bytes(), page * 2);
}

#[test]
fn fast_call_eligible_deep_chain_is_linear_and_lazy_batch_stops_at_limit() {
    let n = 4096usize;
    let types = TypeTable::finish(vec![scalar_type(TypeKind::Int)], Vec::new()).expect("types");
    let param = ParameterDef {
        ty: 0,
        ownership: ParamOwnership::Owned,
    };
    let mut strings = vec!["Main".to_string()];
    let mut functions = Vec::with_capacity(n);
    for i in 0..n {
        strings.push(format!("Main.f{i}"));
        let code = if i + 1 < n {
            [
                op(Opcode::Call, 1, &[1, (i + 1) as u32, 0]),
                op(Opcode::Ret, 0, &[1]),
            ]
            .concat()
        } else {
            [op(Opcode::AddInt, 0, &[1, 0, 0]), op(Opcode::Ret, 0, &[1])].concat()
        };
        functions.push(FunctionDef {
            name: (i + 1) as u32,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![param],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0],
            code,
        });
    }
    let raw = BytecodeFile {
        header: Header {
            magic: BYTECODE_MAGIC,
            major: BYTECODE_MAJOR,
            minor: BYTECODE_MINOR,
            flags: BYTECODE_FLAGS_NONE,
            checksum: 0,
        },
        program_checksum: 0,
        strings,
        types,
        constants: Vec::new(),
        globals: Vec::new(),
        init: Vec::new(),
        functions,
        code_offsets: Vec::new(),
        modules: vec![ModuleDef {
            name: 0,
            capability_mask: 0,
            types: Vec::new(),
            functions: (0..n as u32).collect(),
            globals: Vec::new(),
        }],
        files: Vec::new(),
        debug: vec![empty_debug(); n],
        services: Vec::new(),
    };
    let verified = mo_bytecode::verify_file(&raw).expect("verify");
    let mut worth = vec![true; n];
    worth[n - 1] = false;
    let start = std::time::Instant::now();
    let fast = crate::compiler::fast_call_eligible(&verified, &worth).expect("fast eligible");
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "fast_call_eligible took {:?}",
        start.elapsed()
    );
    assert!(fast.iter().all(|&f| !f));
}

#[test]
fn wide_register_bitset_liveness_and_oversized_lazy_skip() {
    if !host_supports_jit() {
        return;
    }
    let types = TypeTable::finish(vec![scalar_type(TypeKind::Int)], Vec::new()).expect("types");
    let param = ParameterDef {
        ty: 0,
        ownership: ParamOwnership::Owned,
    };
    let wide_code = [
        op(Opcode::AddInt, 0, &[65, 0, 0]),
        op(Opcode::AddInt, 0, &[129, 65, 0]),
        op(Opcode::AddInt, 0, &[129, 129, 65]),
        op(Opcode::Ret, 0, &[129]),
    ]
    .concat();
    let oversized_regs = 1024usize;
    let repeat_ops =
        (mo_def::limits::MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize / oversized_regs) / 4 + 2;
    let mut oversized_code = Vec::with_capacity(repeat_ops * 4 + 2);
    for _ in 0..repeat_ops {
        oversized_code.extend_from_slice(&op(Opcode::AddInt, 0, &[1, 0, 0]));
    }
    oversized_code.extend_from_slice(&op(Opcode::Ret, 0, &[1]));
    assert!(
        oversized_code.len() * oversized_regs
            > mo_def::limits::MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize
    );
    let raw = BytecodeFile {
        header: Header {
            magic: BYTECODE_MAGIC,
            major: BYTECODE_MAJOR,
            minor: BYTECODE_MINOR,
            flags: BYTECODE_FLAGS_NONE,
            checksum: 0,
        },
        program_checksum: 0,
        strings: vec![
            "Main".to_string(),
            "Main.wide".to_string(),
            "Main.oversized".to_string(),
        ],
        types,
        constants: Vec::new(),
        globals: Vec::new(),
        init: Vec::new(),
        functions: vec![
            FunctionDef {
                name: 1,
                module: 0,
                kind: FunctionKind::Function,
                spec_code: false,
                parameters: vec![param],
                result_type: 0,
                capture_types: Vec::new(),
                register_types: vec![0; 130],
                code: wide_code,
            },
            FunctionDef {
                name: 2,
                module: 0,
                kind: FunctionKind::Function,
                spec_code: false,
                parameters: vec![param],
                result_type: 0,
                capture_types: Vec::new(),
                register_types: vec![0; oversized_regs],
                code: oversized_code,
            },
        ],
        code_offsets: Vec::new(),
        modules: vec![ModuleDef {
            name: 0,
            capability_mask: 0,
            types: Vec::new(),
            functions: vec![0, 1],
            globals: Vec::new(),
        }],
        files: Vec::new(),
        debug: vec![empty_debug(); 2],
        services: Vec::new(),
    };
    let verified = mo_bytecode::verify_file(&raw).expect("verify");
    let scalars: Vec<_> = verified.functions[0]
        .register_types
        .iter()
        .map(|&ty| crate::safepoint::Scalar::for_type(&verified, ty))
        .collect();
    let analysis = crate::safepoint::analyze(&verified, 0, &scalars).expect("analyze wide");
    assert_eq!(analysis.readable[&0], vec![0]);
    assert_eq!(analysis.readable[&4], vec![0, 65]);
    assert_eq!(analysis.readable[&8], vec![65, 129]);
    assert_eq!(analysis.readable[&12], vec![129]);

    let jit = CompiledJitImage::new_lazy(verified).expect("lazy jit");
    assert!(jit.compile_hot(0));
    assert!(jit.can_enter(0));
    assert!(!jit.compile_hot(1));
    assert!(!jit.can_enter(1));
}
