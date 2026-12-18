#![forbid(unsafe_code)]
#![cfg(feature = "jit")]

use std::error::Error;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{
    AnchorExpectation, BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
    BytecodeFile, ConstantDef, ConstantValue, DebugEntry, FunctionDef, FunctionKind, Header,
    ModuleDef, NO_INDEX, ParamOwnership, ParameterDef, TypeCase, TypeDef, TypeKind,
    VerifiedBytecode,
};
use mo_def::Opcode;
use mo_def::limits::{MO_TIME_MAX_US, MO_TIME_MIN_US};
use mo_heap::Value;
use mo_host::HostContext;
use mo_vm::{Engine, Image, Limits, Outcome, Process, render_defect_raw};

type TestResult<T> = Result<T, Box<dyn Error>>;

fn op(code: Opcode, variable: u32, operands: &[u32]) -> Vec<u32> {
    [
        &[(variable << mo_bytecode::OPCODE_VARIABLE_SHIFT) | u32::from(code.number())],
        operands,
    ]
    .concat()
}

fn function(name: u32, code: Vec<u32>) -> FunctionDef {
    let parameter = ParameterDef {
        ty: 0,
        ownership: ParamOwnership::Owned,
    };
    FunctionDef {
        name,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![parameter; 2],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0; 3],
        code,
    }
}

fn file(kind: TypeKind, operator: Opcode) -> TestResult<VerifiedBytecode> {
    let types = TypeTable::finish(
        vec![TypeDef {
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
        }],
        Vec::new(),
    )?;
    let debug = DebugEntry {
        spans: Vec::new(),
        names: Vec::new(),
        text: NO_INDEX,
        file: NO_INDEX,
        start: 0,
        end: 0,
        subject: NO_INDEX,
        expectation: AnchorExpectation::NotAnchor,
        lines: Vec::new(),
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
        strings: vec!["Main".into(), "Main.entry".into(), "Main.arithmetic".into()],
        types,
        constants: Vec::new(),
        globals: Vec::new(),
        init: Vec::new(),
        functions: vec![
            function(
                1,
                [op(Opcode::Call, 2, &[2, 1, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
            ),
            function(
                2,
                [op(operator, 0, &[2, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
            ),
        ],
        code_offsets: vec![0, 0],
        modules: vec![ModuleDef {
            name: 0,
            types: Vec::new(),
            functions: vec![0, 1],
            globals: Vec::new(),
            capability_mask: mo_bytecode::CAPABILITY_MASK_ALL,
        }],
        files: Vec::new(),
        debug: vec![debug; 2],
        services: Vec::new(),
    };
    Ok(mo_bytecode::verify_file(&raw)?)
}

fn run(
    image: &Image,
    limits: Limits,
    args: Vec<Value>,
    work: u64,
    engine: Engine,
    bits: fn(Value) -> u64,
) -> TestResult<(Result<u64, String>, u64)> {
    let mut process = Process::new(image, limits, HostContext::stdio(Vec::new(), Vec::new()));
    process.set_engine_eager(engine)?;
    let (outcome, steps) = process.call_with_budget(0, args, work);
    let value = match outcome {
        Outcome::Returned(value) => Ok(bits(value)),
        Outcome::Failed(defect) | Outcome::Stopped(defect) => {
            Err(render_defect_raw(image.file(), &defect))
        }
    };
    Ok((value, steps))
}

#[test]
fn direct_calls_preserve_remainder_edges_work_and_defect_frames() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let limits = Limits::default();
    let file = file(TypeKind::Int, Opcode::RemInt)?;
    mo_bytecode::verify::verify_module(&file)?;
    let image = Image::init(file, limits).map_err(|error| error.1.reason)?;
    let bits = |v: Value| v.as_int() as u64;
    for (lhs, rhs) in [(i64::MIN, -1), (7, 2), (-7, 2), (3, 0)] {
        for depth in [1, limits.call_depth] {
            let limits = Limits {
                call_depth: depth,
                ..limits
            };
            for work in 0..=5 {
                let args = vec![Value::Int(lhs), Value::Int(rhs)];
                let vm = run(&image, limits, args.clone(), work, Engine::Vm, bits)?;
                let jit = run(&image, limits, args, work, Engine::Jit, bits)?;
                assert_eq!(jit, vm, "{lhs} % {rhs}, work {work}, depth {depth}");
            }
        }
    }
    assert_eq!(
        run(
            &image,
            limits,
            vec![Value::Int(i64::MIN), Value::Int(-1)],
            5,
            Engine::Jit,
            bits
        )?,
        (Ok(0), 4)
    );
    Ok(())
}

#[test]
fn float_remainder_matches_vm_bits() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let limits = Limits::default();
    let file = file(TypeKind::Float, Opcode::RemFloat)?;
    mo_bytecode::verify::verify_module(&file)?;
    let image = Image::init(file, limits).map_err(|error| error.1.reason)?;
    let bits = |v: Value| v.as_float().to_bits();
    for (lhs, rhs) in [
        (3.5, 2.0),
        (-0.0, 3.0),
        (f64::NAN, 4.0),
        (f64::INFINITY, 6.0),
    ] {
        let args = vec![Value::Float(lhs), Value::Float(rhs)];
        let vm = run(&image, limits, args.clone(), 10, Engine::Vm, bits)?;
        let jit = run(&image, limits, args, 10, Engine::Jit, bits)?;
        assert_eq!(jit, vm, "{lhs} % {rhs}");
    }
    Ok(())
}

#[test]
fn exceeding_the_function_limit_falls_back_to_vm() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let limits = Limits::default();
    let mut raw = file(TypeKind::Int, Opcode::AddInt)?.to_unverified();
    let count = mo_def::limits::MO_LIMIT_JIT_FUNCTIONS as usize + 1;
    let template = raw.functions[1].clone();
    raw.functions.resize(count, template);
    raw.code_offsets.resize(count, 0);
    raw.debug.resize(count, empty_debug());
    raw.modules[0].functions = (0..count as u32).collect();
    let file = mo_bytecode::verify_file(&raw)?;
    assert!(matches!(
        mo_jit::CompiledJitImage::compile(&file),
        Err(mo_jit::JitError::TooManyFunctions(size)) if size == count
    ));
    let image = Image::init(file, limits).map_err(|error| error.1.reason)?;
    let args = vec![Value::Int(3), Value::Int(4)];
    assert_eq!(
        run(&image, limits, args, 10, Engine::Jit, |v| v.as_int() as u64)?,
        (Ok(7), 4)
    );
    Ok(())
}

fn plain_type(kind: TypeKind, is_reference: bool) -> TypeDef {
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
        is_reference,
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

fn build_module(
    strings: Vec<String>,
    type_defs: Vec<TypeDef>,
    constants: Vec<ConstantDef>,
    functions: Vec<FunctionDef>,
) -> TestResult<VerifiedBytecode> {
    let fn_count = functions.len();
    let types = TypeTable::finish(type_defs, Vec::new())?;
    let file = BytecodeFile {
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
        constants,
        globals: Vec::new(),
        init: Vec::new(),
        functions,
        code_offsets: vec![0; fn_count],
        modules: vec![ModuleDef {
            name: 0,
            types: Vec::new(),
            functions: (0..fn_count as u32).collect(),
            globals: Vec::new(),
            capability_mask: mo_bytecode::CAPABILITY_MASK_ALL,
        }],
        files: Vec::new(),
        debug: vec![empty_debug(); fn_count],
        services: Vec::new(),
    };
    Ok(mo_bytecode::verify_file(&file)?)
}

#[test]
fn diverging_non_scalar_callee_compiles_and_matches_vm() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let spin_fn = FunctionDef {
        name: 2,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![ParameterDef {
            ty: 0,
            ownership: ParamOwnership::Owned,
        }],
        result_type: 2,
        capture_types: Vec::new(),
        register_types: vec![0],
        code: op(Opcode::Jump, 0, &[0]),
    };
    let mut entry_code = Vec::new();
    let branch_at = entry_code.len();
    entry_code.extend(op(Opcode::Branch, 0, &[0, 0, 0]));
    let call_pc = entry_code.len() as u32;
    entry_code.extend(op(Opcode::Call, 1, &[2, 1, 1]));
    entry_code.extend(op(Opcode::Ret, 0, &[2]));
    let ok_pc = entry_code.len() as u32;
    entry_code.extend(op(Opcode::Const, 0, &[3, 0]));
    entry_code.extend(op(Opcode::Dup, 0, &[2, 3]));
    entry_code.extend(op(Opcode::Clear, 0, &[3]));
    entry_code.extend(op(Opcode::Ret, 0, &[2]));
    entry_code[branch_at + 2] = call_pc;
    entry_code[branch_at + 3] = ok_pc;

    let entry_fn = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![
            ParameterDef {
                ty: 1,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 2,
        capture_types: Vec::new(),
        register_types: vec![1, 0, 2, 2],
        code: entry_code,
    };

    let file = build_module(
        vec![
            "Main".into(),
            "Main.entry".into(),
            "Main.spin".into(),
            "ok".into(),
        ],
        vec![
            plain_type(TypeKind::Int, false),
            plain_type(TypeKind::Bool, false),
            plain_type(TypeKind::Text, true),
        ],
        vec![ConstantDef {
            ty: 2,
            value: ConstantValue::Text(3),
        }],
        vec![entry_fn, spin_fn],
    )?;

    let limits = Limits::default();
    let image = Image::init(file, limits).map_err(|error| error.1.reason)?;
    let args = vec![Value::Bool(false), Value::Int(0)];
    let vm = run(&image, limits, args.clone(), 50, Engine::Vm, |v| {
        v.as_text().len() as u64
    })?;
    let jit = run(&image, limits, args, 50, Engine::Jit, |v| {
        v.as_text().len() as u64
    })?;
    assert_eq!(jit, vm);
    assert_eq!(jit.0, Ok(2));
    Ok(())
}

fn build_live_locals_recursion_module(live_count: usize) -> TestResult<VerifiedBytecode> {
    let mut reg_types = vec![0u32; 2 + live_count + 2];
    let cond_reg = (2 + live_count) as u32;
    let const_reg = (2 + live_count + 1) as u32;
    reg_types[cond_reg as usize] = 1;
    let mut code = Vec::new();
    code.extend(op(Opcode::Const, 0, &[const_reg, 0]));
    code.extend(op(Opcode::LeInt, 0, &[cond_reg, 0, const_reg]));
    let branch_at = code.len();
    code.extend(op(Opcode::Branch, 0, &[cond_reg, 0, 0]));
    let base_pc = code.len() as u32;
    code.extend(op(Opcode::Ret, 0, &[1]));
    let rec_pc = code.len() as u32;
    code.extend(op(Opcode::Const, 0, &[const_reg, 1]));
    code.extend(op(Opcode::AddInt, 0, &[2, 1, 0]));
    for i in 1..live_count {
        let dst = (2 + i) as u32;
        let prev = (2 + i - 1) as u32;
        code.extend(op(Opcode::AddInt, 0, &[dst, prev, const_reg]));
    }
    let next_n = const_reg;
    code.extend(op(Opcode::SubInt, 0, &[next_n, 0, const_reg]));
    let last_live = (2 + live_count - 1) as u32;
    code.extend(op(Opcode::Call, 2, &[1, 1, next_n, last_live]));
    for i in 0..live_count {
        let r = (2 + i) as u32;
        code.extend(op(Opcode::AddInt, 0, &[1, 1, r]));
    }
    code.extend(op(Opcode::Ret, 0, &[1]));
    code[branch_at + 2] = base_pc;
    code[branch_at + 3] = rec_pc;

    let entry = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 0],
        code: [op(Opcode::Call, 2, &[2, 1, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
    };
    let recurse = FunctionDef {
        name: 2,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: reg_types,
        code,
    };

    build_module(
        vec!["Main".into(), "Main.entry".into(), "Main.recurse".into()],
        vec![
            plain_type(TypeKind::Int, false),
            plain_type(TypeKind::Bool, false),
        ],
        vec![
            ConstantDef {
                ty: 0,
                value: ConstantValue::Immediate64(0i64.to_le_bytes()),
            },
            ConstantDef {
                ty: 0,
                value: ConstantValue::Immediate64(1i64.to_le_bytes()),
            },
        ],
        vec![entry, recurse],
    )
}

#[test]
fn deep_fast_call_and_large_frame_recursion_stay_within_small_os_stack() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    for (live_count, depth) in [(48usize, 400i64), (80usize, 250i64)] {
        let file = build_live_locals_recursion_module(live_count)?;
        let handle = std::thread::Builder::new()
            .name(format!("jit-small-stack-{live_count}"))
            .stack_size(512 * 1024)
            .spawn(move || -> Result<(), String> {
                let limits = Limits::default();
                let image = Image::init(file, limits).map_err(|error| error.1.reason)?;
                let args = vec![Value::Int(depth), Value::Int(3)];
                let vm = run(&image, limits, args.clone(), 10_000_000, Engine::Vm, |v| {
                    v.as_int() as u64
                })
                .map_err(|e| e.to_string())?;
                let jit = run(&image, limits, args, 10_000_000, Engine::Jit, |v| {
                    v.as_int() as u64
                })
                .map_err(|e| e.to_string())?;
                assert_eq!(jit, vm, "live_count={live_count}, depth={depth}");
                assert!(jit.0.is_ok(), "unexpected stop: {:?}", jit.0);
                Ok(())
            })?;
        handle
            .join()
            .map_err(|_| "small-stack recursion thread panicked")??;
    }
    Ok(())
}

#[test]
fn fast_call_unwind_covers_stack_limit_preemption_and_traps() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let file = build_live_locals_recursion_module(8)?;
    let image = Image::init(file, Limits::default()).map_err(|error| error.1.reason)?;
    let bits = |v: Value| v.as_int() as u64;

    let stack_limits = Limits {
        stack_size: 4096,
        ..Limits::default()
    };
    let args = vec![Value::Int(100), Value::Int(1)];
    let vm_stack = run(
        &image,
        stack_limits,
        args.clone(),
        100_000,
        Engine::Vm,
        bits,
    )?;
    let jit_stack = run(&image, stack_limits, args, 100_000, Engine::Jit, bits)?;
    assert_eq!(jit_stack, vm_stack);
    assert!(
        jit_stack
            .0
            .as_ref()
            .is_err_and(|msg| msg.contains("--max-stack"))
    );

    let default_limits = Limits::default();
    for work in 0..=60 {
        let args = vec![Value::Int(6), Value::Int(1)];
        let vm = run(&image, default_limits, args.clone(), work, Engine::Vm, bits)?;
        let jit = run(&image, default_limits, args, work, Engine::Jit, bits)?;
        assert_eq!(jit, vm, "preemption work={work}");
    }

    for (kind, operator, lhs, rhs, expected_err) in [
        (TypeKind::Int, Opcode::DivInt, i64::MIN, -1, "overflow: Int"),
        (TypeKind::Int, Opcode::DivInt, 10, 0, "dividing by zero"),
        (
            TypeKind::Duration,
            Opcode::AddDuration,
            i64::MAX,
            1,
            "overflow: Duration",
        ),
        (
            TypeKind::Time,
            Opcode::AddTime,
            MO_TIME_MAX_US,
            1,
            "time outside years 1 to 9999",
        ),
    ] {
        let types = if operator == Opcode::AddTime {
            vec![
                plain_type(TypeKind::Time, false),
                plain_type(TypeKind::Duration, false),
            ]
        } else {
            vec![plain_type(kind, false)]
        };
        let p1_ty = if operator == Opcode::AddTime { 1 } else { 0 };
        let entry = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: p1_ty,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, p1_ty, 0],
            code: [op(Opcode::Call, 2, &[2, 1, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
        };
        let mid = FunctionDef {
            name: 2,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: entry.parameters.clone(),
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, p1_ty, 0],
            code: [op(Opcode::Call, 2, &[2, 2, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
        };
        let leaf = FunctionDef {
            name: 3,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: entry.parameters.clone(),
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, p1_ty, 0],
            code: [op(operator, 0, &[2, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
        };
        let trap_file = build_module(
            vec![
                "Main".into(),
                "Main.entry".into(),
                "Main.mid".into(),
                "Main.leaf".into(),
            ],
            types,
            Vec::new(),
            vec![entry, mid, leaf],
        )?;
        let trap_img = Image::init(trap_file, default_limits).map_err(|e| e.1.reason)?;
        let args = match operator {
            Opcode::AddTime => vec![Value::Time(lhs), Value::Duration(rhs)],
            Opcode::AddDuration => vec![Value::Duration(lhs), Value::Duration(rhs)],
            _ => vec![Value::Int(lhs), Value::Int(rhs)],
        };
        let extract = |v: Value| match v {
            Value::Int(n) => n as u64,
            Value::Time(t) => t as u64,
            Value::Duration(d) => d as u64,
            _ => 0,
        };
        let vm = run(
            &trap_img,
            default_limits,
            args.clone(),
            20,
            Engine::Vm,
            extract,
        )?;
        let jit = run(&trap_img, default_limits, args, 20, Engine::Jit, extract)?;
        assert_eq!(jit, vm, "trap {operator:?}");
        assert!(
            jit.0.as_ref().is_err_and(|msg| msg.contains(expected_err)),
            "expected {expected_err}, got {:?}",
            jit.0
        );
    }
    Ok(())
}

#[test]
fn scalar_edge_cases_and_float_order_match_vm() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let ordering = TypeDef {
        kind: TypeKind::Choice,
        parameters: Vec::new(),
        result: NO_INDEX,
        function: NO_INDEX,
        capability: None,
        name_idx: Some(3),
        name: Some("Ordering".into()),
        fields: Vec::new(),
        cases: vec![
            TypeCase {
                name_idx: 4,
                name: "Less".into(),
                unnamed: false,
                fields: Vec::new(),
            },
            TypeCase {
                name_idx: 5,
                name: "Equal".into(),
                unnamed: false,
                fields: Vec::new(),
            },
            TypeCase {
                name_idx: 6,
                name: "Greater".into(),
                unnamed: false,
                fields: Vec::new(),
            },
        ],
        is_reference: false,
        has_fields: false,
    };
    let entry = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 1,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 1],
        code: [op(Opcode::Call, 2, &[2, 1, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
    };
    let cmp_fn = FunctionDef {
        name: 2,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: entry.parameters.clone(),
        result_type: 1,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 1],
        code: [
            op(Opcode::CmpFloat, 0, &[2, 0, 1]),
            op(Opcode::Ret, 0, &[2]),
        ]
        .concat(),
    };
    let cmp_file = build_module(
        vec![
            "Main".into(),
            "Main.entry".into(),
            "Main.cmp".into(),
            "Ordering".into(),
            "Less".into(),
            "Equal".into(),
            "Greater".into(),
        ],
        vec![plain_type(TypeKind::Float, false), ordering],
        Vec::new(),
        vec![entry, cmp_fn],
    )?;
    let limits = Limits::default();
    let cmp_img = Image::init(cmp_file, limits).map_err(|e| e.1.reason)?;
    let vals = [
        f64::NEG_INFINITY,
        -1.0,
        -0.0,
        0.0,
        1.0,
        f64::INFINITY,
        f64::NAN,
    ];
    for x in vals {
        for y in vals {
            let args = vec![Value::Float(x), Value::Float(y)];
            let vm = run(&cmp_img, limits, args.clone(), 20, Engine::Vm, |v| {
                u64::from(v.as_tag())
            })?;
            let jit = run(&cmp_img, limits, args, 20, Engine::Jit, |v| {
                u64::from(v.as_tag())
            })?;
            assert_eq!(jit, vm, "CmpFloat({x}, {y})");
        }
    }

    let neg_fn = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![ParameterDef {
            ty: 0,
            ownership: ParamOwnership::Owned,
        }],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0],
        code: [op(Opcode::NegInt, 0, &[1, 0]), op(Opcode::Ret, 0, &[1])].concat(),
    };
    let neg_file = build_module(
        vec!["Main".into(), "Main.neg".into()],
        vec![plain_type(TypeKind::Int, false)],
        Vec::new(),
        vec![neg_fn],
    )?;
    let neg_img = Image::init(neg_file, limits).map_err(|e| e.1.reason)?;
    for x in [i64::MIN, -1, 0, 1, i64::MAX] {
        let args = vec![Value::Int(x)];
        let vm = run(&neg_img, limits, args.clone(), 20, Engine::Vm, |v| {
            v.as_int() as u64
        })?;
        let jit = run(&neg_img, limits, args, 20, Engine::Jit, |v| {
            v.as_int() as u64
        })?;
        assert_eq!(jit, vm, "NegInt({x})");
    }

    let sub_time = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 1,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 1, 0],
        code: [op(Opcode::SubTime, 0, &[2, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
    };
    let time_file = build_module(
        vec!["Main".into(), "Main.sub_time".into()],
        vec![
            plain_type(TypeKind::Time, false),
            plain_type(TypeKind::Duration, false),
        ],
        Vec::new(),
        vec![sub_time],
    )?;
    let time_img = Image::init(time_file, limits).map_err(|e| e.1.reason)?;
    for (t, d) in [
        (MO_TIME_MIN_US, 0),
        (MO_TIME_MIN_US, 1),
        (MO_TIME_MAX_US, -1),
        (MO_TIME_MIN_US, i64::MAX),
    ] {
        let args = vec![Value::Time(t), Value::Duration(d)];
        let vm = run(&time_img, limits, args.clone(), 20, Engine::Vm, |v| {
            v.as_time() as u64
        })?;
        let jit = run(&time_img, limits, args, 20, Engine::Jit, |v| {
            v.as_time() as u64
        })?;
        assert_eq!(jit, vm, "SubTime({t}, {d})");
    }
    Ok(())
}

#[test]
fn jit_helper_panic_unwinds_cleanly_without_abort() -> TestResult<()> {
    use std::io::Write;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct PanickingWriter;

    impl Write for PanickingWriter {
        #[expect(
            clippy::panic,
            reason = "test writer intentionally panics inside JIT FFI helper"
        )]
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            panic!("host writer boom");
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let console_ty = TypeDef {
        kind: TypeKind::Capability,
        parameters: Vec::new(),
        result: NO_INDEX,
        function: NO_INDEX,
        capability: Some(mo_bytecode::Capability::Console),
        name_idx: None,
        name: None,
        fields: Vec::new(),
        cases: Vec::new(),
        is_reference: true,
        has_fields: false,
    };
    let main_fn = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![ParameterDef {
            ty: 0,
            ownership: ParamOwnership::Owned,
        }],
        result_type: 3,
        capture_types: Vec::new(),
        register_types: vec![0, 1, 1, 2, 3],
        code: [
            op(Opcode::Const, 0, &[1, 1]),
            op(Opcode::AddInt, 0, &[2, 1, 1]),
            op(Opcode::Const, 0, &[3, 0]),
            op(
                Opcode::Host,
                2,
                &[4, mo_def::HostOpId::ConsolePrint as u32, 0, 3],
            ),
            op(Opcode::Drop, 0, &[0]),
            op(Opcode::Ret, 0, &[4]),
        ]
        .concat(),
    };
    let file = build_module(
        vec!["Main".into(), "main".into(), "boom".into()],
        vec![
            console_ty,
            plain_type(TypeKind::Int, false),
            plain_type(TypeKind::Text, true),
            plain_type(TypeKind::Unit, false),
        ],
        vec![
            ConstantDef {
                ty: 2,
                value: ConstantValue::Text(2),
            },
            ConstantDef {
                ty: 1,
                value: ConstantValue::Immediate64(1i64.to_le_bytes()),
            },
        ],
        vec![main_fn],
    )?;
    let compiled = mo_jit::CompiledJitImage::compile(&file)?;
    assert!(compiled.can_enter(0));

    let limits = Limits::default();
    let image = Image::init(file, limits).map_err(|error| error.1.reason)?;
    let host = HostContext::with_io(
        Vec::new(),
        Vec::new(),
        std::io::empty(),
        PanickingWriter,
        Vec::new(),
    );
    let mut process = Process::new(&image, limits, host);
    process.set_engine_eager(Engine::Jit)?;

    let caught = catch_unwind(AssertUnwindSafe(|| process.call_main_counted(0, Some(100))));
    let Err(payload) = caught else {
        return Err("panic in JIT FFI helper must unwind cleanly into Rust".into());
    };
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("");
    assert_eq!(message, "host writer boom");
    Ok(())
}

#[test]
fn lazy_tiering_and_loop_osr_match_vm_exactly() -> TestResult<()> {
    if !mo_jit::host_supports_jit() {
        return Ok(());
    }
    let int_ty = TypeDef {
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
    };
    let bool_ty = TypeDef {
        kind: TypeKind::Bool,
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
    };
    let types = TypeTable::finish(vec![int_ty, bool_ty], Vec::new())?;
    let param = ParameterDef {
        ty: 0,
        ownership: ParamOwnership::Owned,
    };
    let helper_fn = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![param; 2],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 0],
        code: [op(Opcode::AddInt, 0, &[2, 0, 1]), op(Opcode::Ret, 0, &[2])].concat(),
    };
    let loop_head = 9u32;
    let body_pc = 17u32;
    let exit_pc = 30u32;
    let osr_loop_fn = FunctionDef {
        name: 2,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![param],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0, 0, 1, 0],
        code: [
            op(Opcode::Const, 0, &[1, 0]),
            op(Opcode::Const, 0, &[2, 0]),
            op(Opcode::Const, 0, &[4, 1]),
            op(Opcode::LtInt, 0, &[3, 1, 0]),
            op(Opcode::Branch, 0, &[3, body_pc, exit_pc]),
            op(Opcode::Clear, 0, &[3]),
            op(Opcode::Call, 2, &[2, 0, 2, 1]),
            op(Opcode::AddInt, 0, &[1, 1, 4]),
            op(Opcode::Jump, 0, &[loop_head]),
            op(Opcode::Ret, 0, &[2]),
        ]
        .concat(),
    };
    let cold_fn = FunctionDef {
        name: 3,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![param],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0, 0],
        code: [op(Opcode::AddInt, 0, &[1, 0, 0]), op(Opcode::Ret, 0, &[1])].concat(),
    };
    let debug = DebugEntry {
        spans: Vec::new(),
        names: Vec::new(),
        text: NO_INDEX,
        file: NO_INDEX,
        start: 0,
        end: 0,
        subject: NO_INDEX,
        expectation: AnchorExpectation::NotAnchor,
        lines: Vec::new(),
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
            "Main.add_helper".into(),
            "Main.sum_loop".into(),
            "Main.cold_double".into(),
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
        ],
        globals: Vec::new(),
        init: Vec::new(),
        functions: vec![helper_fn, osr_loop_fn, cold_fn],
        code_offsets: Vec::new(),
        modules: vec![ModuleDef {
            name: 0,
            capability_mask: 0,
            types: Vec::new(),
            functions: vec![0, 1, 2],
            globals: Vec::new(),
        }],
        files: Vec::new(),
        debug: vec![debug; 3],
        services: Vec::new(),
    };
    let file = mo_bytecode::verify_file(&raw)?;
    let limits = Limits::default();
    let vm_image = Image::init(file.clone(), limits).map_err(|e| e.1.reason)?;
    let mut vm_proc = Process::new(
        &vm_image,
        limits,
        HostContext::stdio(Vec::new(), Vec::new()),
    );
    let (vm_out, vm_steps) = vm_proc.call_with_budget(1, vec![Value::Int(200)], 100_000);
    let (vm_cold_out, vm_cold_steps) = vm_proc.call_with_budget(2, vec![Value::Int(21)], 100_000);

    let mut jit_image = Image::init(file, limits).map_err(|e| e.1.reason)?;
    jit_image.set_engine(Engine::Jit)?;
    let mut jit_proc = Process::new(
        &jit_image,
        limits,
        HostContext::stdio(Vec::new(), Vec::new()),
    );
    jit_proc.set_engine(Engine::Jit)?;
    let (jit_out, jit_steps) = jit_proc.call_with_budget(1, vec![Value::Int(200)], 100_000);
    let (jit_cold_out, jit_cold_steps) =
        jit_proc.call_with_budget(2, vec![Value::Int(21)], 100_000);

    assert_eq!(vm_steps, jit_steps);
    assert_eq!(vm_cold_steps, jit_cold_steps);
    match (vm_out, jit_out) {
        (Outcome::Returned(a), Outcome::Returned(b)) => {
            assert_eq!(a.as_int(), 19_900);
            assert_eq!(a.as_int(), b.as_int());
        }
        _ => return Err("unexpected sum_loop outcomes".into()),
    }
    match (vm_cold_out, jit_cold_out) {
        (Outcome::Returned(a), Outcome::Returned(b)) => {
            assert_eq!(a.as_int(), 42);
            assert_eq!(a.as_int(), b.as_int());
        }
        _ => return Err("unexpected cold_double outcomes".into()),
    }
    Ok(())
}
