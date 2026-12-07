#![forbid(unsafe_code)]
#![cfg(feature = "jit")]

use std::error::Error;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{
    AnchorExpectation, BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
    BytecodeFile, DebugEntry, FunctionDef, FunctionKind, Header, ModuleDef, NO_INDEX,
    ParamOwnership, ParameterDef, TypeDef, TypeKind,
};
use mo_def::Opcode;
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

fn file(kind: TypeKind, operator: Opcode) -> TestResult<BytecodeFile> {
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
    Ok(BytecodeFile {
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
    })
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
    process.set_engine(engine)?;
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
    let mut file = file(TypeKind::Int, Opcode::AddInt)?;
    let count = mo_def::limits::MO_LIMIT_JIT_FUNCTIONS as usize + 1;
    file.functions.resize(count, file.functions[1].clone());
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
