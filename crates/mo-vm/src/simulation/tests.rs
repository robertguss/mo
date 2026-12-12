use super::dispatch::{call_remote_actor, decode_mutating_reply};
use super::shared::{encode_inspect_view_value, push_json_escaped};
use super::*;
use mo_bytecode::types::TypeTable;
use mo_bytecode::{
    AnchorExpectation, BYTECODE_FLAGS_SERVICES, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
    ConstantDef, ConstantValue, DebugEntry, FunctionDef, FunctionKind, Header, LayoutDef,
    LayoutKind, ModuleDef, OPCODE_VARIABLE_SHIFT, ParamOwnership, ParameterDef, ServiceTimer,
    ServiceTool, TypeCase, TypeDef, TypeField,
};
use mo_def::Opcode;

fn insn(op: Opcode, var_count: u32, operands: &[u32]) -> Vec<u32> {
    let mut words = Vec::with_capacity(1 + operands.len());
    words.push((var_count << OPCODE_VARIABLE_SHIFT) | u32::from(op.number()));
    words.extend_from_slice(operands);
    words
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

fn make_service_image() -> Image {
    let mut tup = base_type(TypeKind::Tuple);
    tup.parameters = vec![0, 0];

    let mut sim_err = base_type(TypeKind::Choice);
    sim_err.name = Some("SimulationError".into());
    sim_err.cases = vec![
        TypeCase {
            name_idx: 0,
            name: "ServiceDown".into(),
            fields: vec![],
            unnamed: false,
        },
        TypeCase {
            name_idx: 1,
            name: "ToolFailed".into(),
            fields: vec![],
            unnamed: false,
        },
    ];

    let make_res = |ok_ty: u32| {
        let mut r = base_type(TypeKind::Choice);
        r.name = Some("Result".into());
        r.has_fields = true;
        r.cases = vec![
            TypeCase {
                name_idx: 0,
                name: "Ok".into(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: ok_ty,
                }],
                unnamed: true,
            },
            TypeCase {
                name_idx: 1,
                name: "Error".into(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: 6,
                }],
                unnamed: true,
            },
        ];
        r
    };

    let mut sim_cap = base_type(TypeKind::Capability);
    sim_cap.capability = Some(Capability::Simulation);

    let types = TypeTable::finish(
        vec![
            base_type(TypeKind::Int),
            base_type(TypeKind::Time),
            base_type(TypeKind::Duration),
            base_type(TypeKind::Unit),
            base_type(TypeKind::Text),
            tup,
            sim_err,
            make_res(5),
            make_res(0),
            sim_cap,
        ],
        vec![LayoutDef {
            kind: LayoutKind::Tuple,
            ty: 5,
            case_index: 0,
            function: NO_INDEX,
            fields: vec![0, 0],
        }],
    )
    .unwrap();

    let constants = vec![
        ConstantDef {
            ty: 0,
            value: ConstantValue::Immediate64(10i64.to_le_bytes()),
        },
        ConstantDef {
            ty: 0,
            value: ConstantValue::Immediate64(1i64.to_le_bytes()),
        },
        ConstantDef {
            ty: 2,
            value: ConstantValue::Immediate64(1_000_000i64.to_le_bytes()),
        },
        ConstantDef {
            ty: 4,
            value: ConstantValue::Text(6),
        },
    ];

    let mut c0 = Vec::new();
    c0.extend(insn(Opcode::Const, 0, &[0, 0]));
    c0.extend(insn(Opcode::Ret, 0, &[0]));
    let f_start = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![],
        result_type: 0,
        capture_types: vec![],
        register_types: vec![0],
        code: c0,
    };

    let mut c1 = Vec::new();
    c1.extend(insn(Opcode::AddInt, 0, &[3, 0, 2]));
    c1.extend(insn(Opcode::Construct, 2, &[4, 0, 3, 3]));
    c1.extend(insn(Opcode::Ret, 0, &[4]));
    let f_add = FunctionDef {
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
                ty: 1,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 5,
        capture_types: vec![],
        register_types: vec![0, 1, 0, 0, 5],
        code: c1,
    };

    let mut c2 = Vec::new();
    c2.extend(insn(Opcode::Ret, 0, &[0]));
    let f_get = FunctionDef {
        name: 3,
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
        capture_types: vec![],
        register_types: vec![0, 1],
        code: c2,
    };

    let mut c3 = Vec::new();
    c3.extend(insn(Opcode::Const, 0, &[2, 3]));
    c3.extend(insn(Opcode::Stop, 0, &[2]));
    let f_boom = FunctionDef {
        name: 4,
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
        result_type: 5,
        capture_types: vec![],
        register_types: vec![0, 1, 4],
        code: c3,
    };

    let mut c4 = Vec::new();
    c4.extend(insn(Opcode::Const, 0, &[0, 2]));
    c4.extend(insn(Opcode::Ret, 0, &[0]));
    let f_interval = FunctionDef {
        name: 5,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![],
        result_type: 2,
        capture_types: vec![],
        register_types: vec![2],
        code: c4,
    };

    let mut c5 = Vec::new();
    c5.extend(insn(Opcode::Const, 0, &[2, 1]));
    c5.extend(insn(Opcode::AddInt, 0, &[3, 0, 2]));
    c5.extend(insn(Opcode::Ret, 0, &[3]));
    let f_tick = FunctionDef {
        name: 5,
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
        capture_types: vec![],
        register_types: vec![0, 1, 0, 0],
        code: c5,
    };

    let functions = vec![f_start, f_add, f_get, f_boom, f_interval, f_tick];
    let debug = vec![
        DebugEntry {
            spans: vec![],
            names: vec![],
            text: NO_INDEX,
            file: NO_INDEX,
            start: 0,
            end: 0,
            subject: NO_INDEX,
            expectation: AnchorExpectation::NotAnchor,
            lines: vec![],
        };
        functions.len()
    ];

    let service = ServiceDef {
        module: 0,
        state_type: 0,
        start: 0,
        token_env: 7,
        tools: vec![
            ServiceTool {
                name: 2,
                function: 1,
                read_only: false,
                argument_types: vec![0],
                result_type: 5,
                description: 0,
                argument_names: vec![8],
            },
            ServiceTool {
                name: 3,
                function: 2,
                read_only: true,
                argument_types: vec![],
                result_type: 0,
                description: 0,
                argument_names: vec![],
            },
            ServiceTool {
                name: 4,
                function: 3,
                read_only: false,
                argument_types: vec![],
                result_type: 5,
                description: 0,
                argument_names: vec![],
            },
        ],
        timers: vec![ServiceTimer {
            function: 5,
            interval: 4,
        }],
        shapes: vec![],
    };

    let file = BytecodeFile {
        header: Header {
            magic: BYTECODE_MAGIC,
            major: BYTECODE_MAJOR,
            minor: BYTECODE_MINOR,
            flags: BYTECODE_FLAGS_SERVICES,
            checksum: 0,
        },
        program_checksum: 0x1234_5678,
        strings: vec![
            "Counter".into(),
            "start".into(),
            "add".into(),
            "get".into(),
            "boom".into(),
            "tick".into(),
            "kaboom".into(),
            "".into(),
            "delta".into(),
        ],
        types,
        constants,
        globals: vec![],
        init: vec![],
        code_offsets: vec![0; functions.len()],
        functions,
        modules: vec![ModuleDef {
            name: 0,
            types: vec![],
            functions: vec![0, 1, 2, 3, 4, 5],
            globals: vec![],
            capability_mask: mo_bytecode::CAPABILITY_MASK_ALL,
        }],
        files: vec![],
        debug,
        services: vec![service],
    };
    Image::init(file, Limits::default()).unwrap()
}

#[test]
fn simulation_lifecycle_timers_durability_crash_restart_and_supervisor() {
    let image = make_service_image();
    let prog = ProgramView::from_image(&image);
    let heap = Heap::new(16 << 20);

    let sim = exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)]).unwrap();
    let g0 = exec_sim(
        &prog,
        &heap,
        SimOpId::Send,
        0,
        1,
        8,
        std::slice::from_ref(&sim),
    )
    .unwrap();
    assert_eq!(
        heap.extract_case_field(&image.file.types, 8, &g0, 0, 0)
            .as_int(),
        11
    );

    let a1 = exec_sim(
        &prog,
        &heap,
        SimOpId::Send,
        0,
        0,
        7,
        &[sim.clone(), Value::Int(5)],
    )
    .unwrap();
    let tup = heap.extract_case_field(&image.file.types, 7, &a1, 0, 0);
    assert_eq!(heap.extract_field(&tup, 0).as_int(), 16);

    exec_sim(
        &prog,
        &heap,
        SimOpId::Advance,
        0,
        0,
        3,
        &[sim.clone(), Value::Duration(3_000_000)],
    )
    .unwrap();
    let g1 = exec_sim(
        &prog,
        &heap,
        SimOpId::Send,
        0,
        1,
        8,
        std::slice::from_ref(&sim),
    )
    .unwrap();
    assert_eq!(
        heap.extract_case_field(&image.file.types, 8, &g1, 0, 0)
            .as_int(),
        19
    );

    assert!(
        exec_sim(
            &prog,
            &heap,
            SimOpId::Advance,
            0,
            0,
            3,
            &[sim.clone(), Value::Duration(-1)]
        )
        .is_err()
    );
    assert_eq!(
        exec_sim(
            &prog,
            &heap,
            SimOpId::Restart,
            0,
            0,
            3,
            std::slice::from_ref(&sim)
        )
        .err()
        .as_deref(),
        Some("Actor.restart needs a crashed or stopped service")
    );

    exec_sim(
        &prog,
        &heap,
        SimOpId::Crash,
        0,
        0,
        3,
        std::slice::from_ref(&sim),
    )
    .unwrap();
    let down = exec_sim(
        &prog,
        &heap,
        SimOpId::Send,
        0,
        1,
        8,
        std::slice::from_ref(&sim),
    )
    .unwrap();
    assert_eq!(down.as_tag(), 1);
    let err_val = heap.extract_case_field(&image.file.types, 8, &down, 1, 0);
    assert_eq!(err_val.as_tag(), 0);

    exec_sim(
        &prog,
        &heap,
        SimOpId::Restart,
        0,
        0,
        3,
        std::slice::from_ref(&sim),
    )
    .unwrap();
    let g2 = exec_sim(
        &prog,
        &heap,
        SimOpId::Send,
        0,
        1,
        8,
        std::slice::from_ref(&sim),
    )
    .unwrap();
    assert_eq!(
        heap.extract_case_field(&image.file.types, 8, &g2, 0, 0)
            .as_int(),
        20
    );

    for _ in 0..15 {
        let r = exec_sim(
            &prog,
            &heap,
            SimOpId::Send,
            0,
            2,
            7,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        assert_eq!(r.as_tag(), 1);
        let e = heap.extract_case_field(&image.file.types, 7, &r, 1, 0);
        assert_eq!(e.as_tag(), 1);
    }
    let stopped = exec_sim(
        &prog,
        &heap,
        SimOpId::Send,
        0,
        1,
        8,
        std::slice::from_ref(&sim),
    )
    .unwrap();
    assert_eq!(stopped.as_tag(), 1);
    assert_eq!(
        heap.extract_case_field(&image.file.types, 8, &stopped, 1, 0)
            .as_tag(),
        0
    );
    drop(sim);

    let mut sims = Vec::new();
    for _ in 0..MO_LIMIT_STORES {
        sims.push(exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)]).unwrap());
    }
    assert_eq!(
        exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)])
            .err()
            .as_deref(),
        Some("Simulation.start: MO_LIMIT_STORES (8) or store memory limit")
    );
    sims.clear();
    let _reopened = exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)]).unwrap();
}

#[test]
fn encode_inspect_view_variants_and_remote_actor_error_paths() {
    let mut s = String::new();
    push_json_escaped(&mut s, "a\"b\\c\nd\re\tf\x01");
    assert_eq!(s, "\"a\\\"b\\\\c\\nd\\re\\tf\\u0001\"");

    let mut base = TypeDef {
        kind: TypeKind::Text,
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
    let text_ty = 0u32;
    let mut list_text = base.clone();
    list_text.kind = TypeKind::List;
    list_text.parameters = vec![text_ty];
    let list_text_ty = 1u32;
    let mut list_list_text = base.clone();
    list_list_text.kind = TypeKind::List;
    list_list_text.parameters = vec![list_text_ty];
    let list_list_text_ty = 2u32;
    let mut pair_text = base.clone();
    pair_text.kind = TypeKind::Tuple;
    pair_text.parameters = vec![text_ty, text_ty];
    let pair_text_ty = 3u32;
    let mut list_pair = base.clone();
    list_pair.kind = TypeKind::List;
    list_pair.parameters = vec![pair_text_ty];
    let list_pair_ty = 4u32;
    let view_ty = 5u32;
    let mut list_view = base.clone();
    list_view.kind = TypeKind::List;
    list_view.parameters = vec![view_ty];
    let list_view_ty = 6u32;

    let tf = |ty: u32| TypeField {
        name_idx: None,
        name: None,
        ty,
    };
    let mut view = base.clone();
    view.kind = TypeKind::Choice;
    view.name = Some("InspectView".to_string());
    view.cases = vec![
        TypeCase {
            name_idx: 0,
            name: "Summary".to_string(),
            fields: vec![tf(text_ty)],
            unnamed: true,
        },
        TypeCase {
            name_idx: 0,
            name: "Table".to_string(),
            fields: vec![tf(text_ty), tf(list_text_ty), tf(list_list_text_ty)],
            unnamed: true,
        },
        TypeCase {
            name_idx: 0,
            name: "Tree".to_string(),
            fields: vec![tf(text_ty), tf(list_view_ty)],
            unnamed: true,
        },
        TypeCase {
            name_idx: 0,
            name: "KeyValues".to_string(),
            fields: vec![tf(text_ty), tf(list_pair_ty)],
            unnamed: true,
        },
        TypeCase {
            name_idx: 0,
            name: "Diff".to_string(),
            fields: vec![tf(text_ty), tf(text_ty)],
            unnamed: true,
        },
        TypeCase {
            name_idx: 0,
            name: "Unknown".to_string(),
            fields: Vec::new(),
            unnamed: false,
        },
    ];
    base.kind = TypeKind::Text;

    let layouts = vec![
        LayoutDef {
            kind: LayoutKind::Tuple,
            ty: pair_text_ty,
            case_index: NO_INDEX,
            function: NO_INDEX,
            fields: vec![text_ty, text_ty],
        },
        LayoutDef {
            kind: LayoutKind::Case,
            ty: view_ty,
            case_index: 1,
            function: NO_INDEX,
            fields: vec![text_ty, list_text_ty, list_list_text_ty],
        },
        LayoutDef {
            kind: LayoutKind::Case,
            ty: view_ty,
            case_index: 2,
            function: NO_INDEX,
            fields: vec![text_ty, list_view_ty],
        },
        LayoutDef {
            kind: LayoutKind::Case,
            ty: view_ty,
            case_index: 3,
            function: NO_INDEX,
            fields: vec![text_ty, list_pair_ty],
        },
        LayoutDef {
            kind: LayoutKind::Case,
            ty: view_ty,
            case_index: 4,
            function: NO_INDEX,
            fields: vec![text_ty, text_ty],
        },
    ];
    let table = TypeTable::finish(
        vec![
            base,
            list_text,
            list_list_text,
            pair_text,
            list_pair,
            view,
            list_view,
        ],
        layouts,
    )
    .expect("type table");
    let heap = Heap::new(1024 * 1024);

    let t_hi = heap.alloc_text("hi".into()).expect("t");
    let t_a = heap.alloc_text("a".into()).expect("t");
    let t_b = heap.alloc_text("b".into()).expect("t");

    let summary = heap
        .make_case(&table, view_ty, 0, vec![t_hi.clone()])
        .expect("summary");
    let mut out = String::new();
    assert!(encode_inspect_view_value(
        &table, view_ty, &summary, &mut out
    ));
    assert_eq!(out, r#"{"kind":"summary","text":"hi"}"#);

    let cols = heap
        .alloc_list(VecDeque::from([t_a.clone(), t_b.clone()]))
        .expect("cols");
    let row = heap
        .alloc_list(VecDeque::from([t_hi.clone(), t_a.clone()]))
        .expect("row");
    let rows = heap.alloc_list(VecDeque::from([row])).expect("rows");
    let tbl = heap
        .make_case(&table, view_ty, 1, vec![t_hi.clone(), cols, rows])
        .expect("table");
    out.clear();
    assert!(encode_inspect_view_value(&table, view_ty, &tbl, &mut out));
    assert!(out.contains(r#""kind":"table""#) && out.contains(r#""columns":["a","b"]"#));

    let children = heap
        .alloc_list(VecDeque::from([summary.clone()]))
        .expect("children");
    let tree = heap
        .make_case(&table, view_ty, 2, vec![t_a.clone(), children])
        .expect("tree");
    out.clear();
    assert!(encode_inspect_view_value(&table, view_ty, &tree, &mut out));
    assert!(out.contains(r#""kind":"tree""#) && out.contains(r#""kind":"summary""#));

    let pair = heap
        .construct(&table, 0, vec![t_a.clone(), t_b.clone()])
        .expect("pair");
    let pairs = heap.alloc_list(VecDeque::from([pair])).expect("pairs");
    let kvs = heap
        .make_case(&table, view_ty, 3, vec![t_hi.clone(), pairs])
        .expect("kvs");
    out.clear();
    assert!(encode_inspect_view_value(&table, view_ty, &kvs, &mut out));
    assert!(out.contains(r#""kind":"key_values""#) && out.contains(r#"["a","b"]"#));

    let diff = heap
        .make_case(&table, view_ty, 4, vec![t_a.clone(), t_b.clone()])
        .expect("diff");
    out.clear();
    assert!(encode_inspect_view_value(&table, view_ty, &diff, &mut out));
    assert_eq!(out, r#"{"kind":"diff","before":"a","after":"b"}"#);

    let unk = heap.make_case(&table, view_ty, 5, Vec::new()).expect("unk");
    assert!(!encode_inspect_view_value(&table, view_ty, &unk, &mut out));
    assert!(!encode_inspect_view_value(&table, text_ty, &t_hi, &mut out));

    let image = make_service_image();
    assert_eq!(inspect_actor_state(&image, 99, &[]).0, "<missing>");
    assert_eq!(
        inspect_actor_state(&image, 0, &[0xff, 0xff]).0,
        "<unprintable>"
    );
    let mut enc_state = Vec::new();
    encode_value(&image.file.types, 0, &Value::Int(42), &mut enc_state).expect("encode");
    assert_eq!(inspect_actor_state(&image, 0, &enc_state).0, "42");

    let dummy_cap = heap
        .alloc_capability(Capability::Console, 0, Rc::new(1u32))
        .expect("cap");
    let args = [dummy_cap];
    assert!(
        call_remote_actor(
            &image.file,
            &heap,
            SimOpId::Send,
            0,
            1,
            1,
            8,
            &args,
            |_, _| ActorCallReply::Down
        )
        .is_err()
    );
    for (reply, expect_err) in [
        (ActorCallReply::Down, false),
        (ActorCallReply::Failed, false),
        (ActorCallReply::MemoryExceeded, true),
        (
            ActorCallReply::CopyInFailed {
                arg_idx: 0,
                refusal: "bad",
            },
            true,
        ),
        (ActorCallReply::CopyOutFailed("bad"), true),
        (ActorCallReply::Other("boom".to_string()), true),
    ] {
        let res = call_remote_actor(
            &image.file,
            &heap,
            SimOpId::Send,
            0,
            0,
            0,
            7,
            &[Value::Unit, Value::Int(1)],
            |_, _| reply,
        );
        assert_eq!(res.is_err(), expect_err);
    }

    let mut ok_reply_bytes = Vec::new();
    encode_value(&image.file.types, 0, &Value::Int(77), &mut ok_reply_bytes)
        .expect("encode mutating ok reply");
    let tuple_res = call_remote_actor(
        &image.file,
        &heap,
        SimOpId::Send,
        0,
        0,
        0,
        7,
        &[Value::Unit, Value::Int(1)],
        |tool_name, _| {
            assert_eq!(tool_name, "add");
            ActorCallReply::MutatingReply {
                is_err: false,
                bytes: ok_reply_bytes.clone(),
            }
        },
    )
    .expect("mutating tuple reply decodes without state bytes");
    let pair_val = heap.extract_case_field(&image.file.types, 7, &tuple_res, 0, 0);
    assert_eq!(heap.extract_field(&pair_val, 1).as_int(), 77);

    let err_on_tuple = call_remote_actor(
        &image.file,
        &heap,
        SimOpId::Send,
        0,
        0,
        0,
        7,
        &[Value::Unit, Value::Int(1)],
        |_, _| ActorCallReply::MutatingReply {
            is_err: true,
            bytes: ok_reply_bytes.clone(),
        },
    );
    assert!(err_on_tuple.is_err());

    let mut res_pair = base_type(TypeKind::Tuple);
    res_pair.parameters = vec![1, 0];
    let mut res_choice = base_type(TypeKind::Choice);
    res_choice.name = Some("Result((Text, Int), Text)".into());
    res_choice.has_fields = true;
    res_choice.cases = vec![
        TypeCase {
            name_idx: 0,
            name: "Ok".into(),
            fields: vec![TypeField {
                name_idx: None,
                name: None,
                ty: 2,
            }],
            unnamed: true,
        },
        TypeCase {
            name_idx: 1,
            name: "Error".into(),
            fields: vec![TypeField {
                name_idx: None,
                name: None,
                ty: 1,
            }],
            unnamed: true,
        },
    ];
    let res_table = TypeTable::finish(
        vec![
            base_type(TypeKind::Int),
            base_type(TypeKind::Text),
            res_pair,
            res_choice,
        ],
        vec![
            LayoutDef {
                kind: LayoutKind::Tuple,
                ty: 2,
                case_index: NO_INDEX,
                function: NO_INDEX,
                fields: vec![1, 0],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: 3,
                case_index: 0,
                function: NO_INDEX,
                fields: vec![2],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: 3,
                case_index: 1,
                function: NO_INDEX,
                fields: vec![1],
            },
        ],
    )
    .expect("res_table");
    let mut pub_ok = Vec::new();
    encode_value(&res_table, 0, &Value::Int(99), &mut pub_ok).expect("pub ok");
    let decoded_ok = decode_mutating_reply(&heap, &res_table, 3, false, &pub_ok, "submit")
        .expect("decode result ok mutating reply");
    assert_eq!(decoded_ok.as_tag(), 0);
    let decoded_pair = heap.extract_case_field(&res_table, 3, &decoded_ok, 0, 0);
    assert_eq!(heap.extract_field(&decoded_pair, 1).as_int(), 99);

    let err_text = heap.alloc_text("full".to_string()).expect("err text");
    let mut pub_err = Vec::new();
    encode_value(&res_table, 1, &err_text, &mut pub_err).expect("pub err");
    let decoded_err = decode_mutating_reply(&heap, &res_table, 3, true, &pub_err, "submit")
        .expect("decode result err mutating reply");
    assert_eq!(decoded_err.as_tag(), 1);
    let err_inner = heap.extract_case_field(&res_table, 3, &decoded_err, 1, 0);
    assert_eq!(value_print(&res_table, 1, &err_inner), "full");
}
