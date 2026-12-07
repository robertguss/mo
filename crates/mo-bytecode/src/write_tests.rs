use mo_def::Opcode;

use crate::types::TypeTable;
use crate::{
    AnchorExpectation, BYTECODE_FLAGS_NONE, BYTECODE_HEADER_SIZE, BYTECODE_MAGIC, BYTECODE_MAJOR,
    BYTECODE_MINOR, BigIntSign, BytecodeFile, Capability, CodeSpan, ConstantDef, ConstantValue,
    DebugEntry, ErrorKind, FunctionDef, FunctionKind, GlobalDef, Header, LayoutDef, LayoutKind,
    ModuleDef, NO_INDEX, OPCODE_VARIABLE_SHIFT, ParamOwnership, ParameterDef, RegisterName,
    ServiceDef, ServiceShape, ServiceTimer, ServiceTool, SpecLine, TypeCase, TypeDef, TypeExport,
    TypeField, TypeKind, disassemble, encode, load, write,
};

fn empty_file() -> BytecodeFile {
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
    }
}

fn bare_type(kind: TypeKind) -> TypeDef {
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

fn op_head(op: Opcode, var_count: u32) -> u32 {
    u32::from(op.number()) | (var_count << OPCODE_VARIABLE_SHIFT)
}

#[test]
fn empty_file_encodes_60_bytes_and_disassembles() {
    let file = empty_file();
    let bytes = write(&file).expect("empty file writes");
    assert_eq!(bytes.len(), BYTECODE_HEADER_SIZE + 10 * 4);

    let decoded = load(&bytes).expect("empty file loads");
    let rewritten = write(&decoded).expect("empty file rewrites");
    assert_eq!(bytes, rewritten);

    let text = disassemble(&bytes).expect("empty file disassembles");
    assert_eq!(
        text,
        "bytecode 0.5 indexed\n\
         strings\nend\n\
         types\nend\n\
         layouts\nend\n\
         constants\nend\n\
         globals\nend\n\
         init\nend\n\
         functions\nend\n\
         modules\nend\n\
         files\nend\n\
         debug\nend\n"
    );
}

#[test]
fn rich_module_round_trips_byte_for_byte_and_disassembles() {
    let mut f = empty_file();
    f.strings = vec![
        "Main".to_string(),
        "Main.main".to_string(),
        "Main.closure".to_string(),
        "Main.g".to_string(),
        "Main.g.init".to_string(),
        "Pair".to_string(),
        "first".to_string(),
        "second".to_string(),
        "Choice".to_string(),
        "None".to_string(),
        "Some".to_string(),
        "hi \"\\ \n\u{00e9}".to_string(),
        "Pair".to_string(),
    ];

    let mut rec = bare_type(TypeKind::Record);
    rec.name = Some("Pair".to_string());
    rec.fields = vec![
        TypeField {
            name_idx: None,
            name: Some("first".to_string()),
            ty: 3,
        },
        TypeField {
            name_idx: None,
            name: Some("second".to_string()),
            ty: 10,
        },
    ];

    let mut choice = bare_type(TypeKind::Choice);
    choice.name = Some("Choice".to_string());
    choice.cases = vec![
        TypeCase {
            name_idx: 9,
            name: "None".to_string(),
            fields: Vec::new(),
            unnamed: false,
        },
        TypeCase {
            name_idx: 10,
            name: "Some".to_string(),
            fields: vec![TypeField {
                name_idx: None,
                name: None,
                ty: 8,
            }],
            unnamed: true,
        },
    ];

    let mut fn_ty = bare_type(TypeKind::Function);
    fn_ty.parameters = vec![3];
    fn_ty.result = 3;

    let mut env_ty = bare_type(TypeKind::Env);
    env_ty.function = 2;

    let mut cap_ty = bare_type(TypeKind::Capability);
    cap_ty.capability = Some(Capability::Console);

    let mut list_ty = bare_type(TypeKind::List);
    list_ty.parameters = vec![3];

    let mut map_ty = bare_type(TypeKind::Map);
    map_ty.parameters = vec![10, 3];

    let types = vec![
        bare_type(TypeKind::Unit),
        bare_type(TypeKind::Bool),
        bare_type(TypeKind::Byte),
        bare_type(TypeKind::Int),
        bare_type(TypeKind::Float),
        bare_type(TypeKind::Char),
        bare_type(TypeKind::Time),
        bare_type(TypeKind::Duration),
        bare_type(TypeKind::Decimal),
        bare_type(TypeKind::Bytes),
        bare_type(TypeKind::Text),
        bare_type(TypeKind::BigInt),
        rec,
        choice,
        fn_ty,
        env_ty,
        cap_ty,
        list_ty,
        map_ty,
    ];

    let layouts = vec![
        LayoutDef {
            kind: LayoutKind::Record,
            ty: 12,
            case_index: NO_INDEX,
            function: NO_INDEX,
            fields: vec![3, 10],
        },
        LayoutDef {
            kind: LayoutKind::Case,
            ty: 13,
            case_index: 1,
            function: NO_INDEX,
            fields: vec![8],
        },
        LayoutDef {
            kind: LayoutKind::Closure,
            ty: 14,
            case_index: NO_INDEX,
            function: 2,
            fields: Vec::new(),
        },
    ];
    f.types = TypeTable::from_raw(types, layouts);

    let mut char_buf = [0u8; 8];
    char_buf[..4].copy_from_slice(&0x1f600u32.to_le_bytes());

    f.constants = vec![
        ConstantDef {
            ty: 0,
            value: ConstantValue::Immediate64([0u8; 8]),
        },
        ConstantDef {
            ty: 1,
            value: ConstantValue::Immediate64(1u64.to_le_bytes()),
        },
        ConstantDef {
            ty: 2,
            value: ConstantValue::Immediate64(255u64.to_le_bytes()),
        },
        ConstantDef {
            ty: 3,
            value: ConstantValue::Immediate64((-42i64).to_le_bytes()),
        },
        ConstantDef {
            ty: 4,
            value: ConstantValue::Immediate64(1.5f64.to_bits().to_le_bytes()),
        },
        ConstantDef {
            ty: 5,
            value: ConstantValue::Immediate64(char_buf),
        },
        ConstantDef {
            ty: 6,
            value: ConstantValue::Immediate64((-1_000_000i64).to_le_bytes()),
        },
        ConstantDef {
            ty: 7,
            value: ConstantValue::Immediate64(500i64.to_le_bytes()),
        },
        ConstantDef {
            ty: 8,
            value: ConstantValue::Decimal128((-1_500_000_000_000_000_000i128).to_le_bytes()),
        },
        ConstantDef {
            ty: 8,
            value: ConstantValue::Decimal128(1i128.to_le_bytes()),
        },
        ConstantDef {
            ty: 8,
            value: ConstantValue::Decimal128(0i128.to_le_bytes()),
        },
        ConstantDef {
            ty: 10,
            value: ConstantValue::Text(11),
        },
        ConstantDef {
            ty: 9,
            value: ConstantValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef]),
        },
        ConstantDef {
            ty: 11,
            value: ConstantValue::BigInt {
                sign: BigIntSign::Zero,
                magnitude: Vec::new(),
            },
        },
        ConstantDef {
            ty: 11,
            value: ConstantValue::BigInt {
                sign: BigIntSign::Negative,
                magnitude: vec![0x01, 0x02],
            },
        },
        ConstantDef {
            ty: 14,
            value: ConstantValue::Closure(2),
        },
    ];

    f.globals = vec![GlobalDef {
        ty: 3,
        name: 3,
        module: 0,
    }];
    f.init = vec![1];

    let f0 = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: Vec::new(),
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0],
        code: vec![op_head(Opcode::Const, 0), 0, 0, op_head(Opcode::Ret, 0), 0],
    };

    let f1 = FunctionDef {
        name: 4,
        module: 0,
        kind: FunctionKind::Init,
        spec_code: false,
        parameters: Vec::new(),
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![3, 0],
        code: vec![
            op_head(Opcode::Const, 0),
            0,
            3,
            op_head(Opcode::SetGlobal, 0),
            0,
            0,
            op_head(Opcode::Const, 0),
            1,
            0,
            op_head(Opcode::Ret, 0),
            1,
        ],
    };

    let f2 = FunctionDef {
        name: 2,
        module: 0,
        kind: FunctionKind::Closure,
        spec_code: false,
        parameters: vec![ParameterDef {
            ty: 3,
            ownership: ParamOwnership::Owned,
        }],
        result_type: 3,
        capture_types: Vec::new(),
        register_types: vec![3, 15],
        code: vec![op_head(Opcode::Drop, 0), 1, op_head(Opcode::Ret, 0), 0],
    };

    f.functions = vec![f0, f1, f2];
    f.modules = vec![ModuleDef {
        name: 0,
        types: vec![TypeExport {
            ty: 12,
            contents_exposed: true,
        }],
        functions: vec![0],
        globals: vec![0],
        capability_mask: crate::CAPABILITY_MASK_ALL,
    }];
    f.files = vec![b"main.mo".to_vec()];
    let mut d0 = empty_debug();
    d0.spans.push(CodeSpan {
        code_offset: 0,
        file: 0,
        start: 0,
        end: 7,
    });
    d0.names.push(RegisterName {
        reg: 0,
        name: 6,
        code_start: 0,
        code_end: 5,
    });
    d0.file = 0;
    d0.start = 0;
    d0.end = 7;
    f.debug = vec![d0, empty_debug(), empty_debug()];

    let bytes = write(&f).expect("rich module writes and verifies");
    let loaded = load(&bytes).expect("rich module loads");
    let bytes2 = write(&loaded).expect("re-write succeeds");
    assert_eq!(
        bytes, bytes2,
        "load -> write must be byte-for-byte identical"
    );

    let text = disassemble(&bytes).expect("disassemble succeeds");
    assert!(
        text.contains(r#"  s11 "hi \"\\ \x0a\xc3\xa9""#),
        "got:\n{text}"
    );
    assert!(
        text.contains("  t12 record s5 [(s6, t3), (s7, t10)]\n"),
        "lowest string index s5 expected:\n{text}"
    );
    assert!(
        text.contains("  t13 choice s8 [(s9, []), (s10, [(-, t8)])]\n"),
        "got:\n{text}"
    );
    assert!(text.contains("  k3 t3 -42\n"), "got:\n{text}");
    assert!(text.contains("  k5 t5 U+1f600\n"), "got:\n{text}");
    assert!(text.contains("  k8 t8 -1.5\n"), "got:\n{text}");
    assert!(
        text.contains("  k9 t8 0.000000000000000001\n"),
        "got:\n{text}"
    );
    assert!(text.contains("  k10 t8 0\n"), "got:\n{text}");
    assert!(
        text.contains("  k12 t9 bytes hex\"deadbeef\"\n"),
        "got:\n{text}"
    );
    assert!(
        text.contains("  k13 t11 bigint zero hex\"\"\n"),
        "got:\n{text}"
    );
    assert!(
        text.contains("  k14 t11 bigint negative hex\"0102\"\n"),
        "got:\n{text}"
    );
    assert!(text.contains("  k15 t14 closure f2\n"), "got:\n{text}");
    assert!(text.contains("  t16 capability Console\n"), "got:\n{text}");
}

#[test]
fn services_section_and_verifier_function_site() {
    let mut bad = empty_file();
    bad.strings = vec!["Main".to_string(), "Main.bad".to_string()];
    bad.types = TypeTable::from_raw(vec![bare_type(TypeKind::Unit)], Vec::new());
    bad.functions = vec![FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: Vec::new(),
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![0],
        code: vec![op_head(Opcode::Ret, 0), 0],
    }];
    bad.modules = vec![ModuleDef {
        name: 0,
        types: Vec::new(),
        functions: vec![0],
        globals: Vec::new(),
        capability_mask: crate::CAPABILITY_MASK_ALL,
    }];
    bad.debug = vec![empty_debug()];

    assert!(
        encode(&bad).is_ok(),
        "structural encode accepts uninitialized ret"
    );
    let err = write(&bad).expect_err("full verify must reject uninitialized ret");
    assert_eq!(err.kind, ErrorKind::Invalid);
    assert_eq!(err.function, Some(0));

    let mut svc = empty_file();
    svc.strings = vec![
        "Svc".to_string(),
        "Svc.start".to_string(),
        "Svc.ping".to_string(),
        "Svc.tick".to_string(),
        "Svc.every".to_string(),
        "SVC_TOKEN".to_string(),
        "ping".to_string(),
        "Ping tool".to_string(),
        "State".to_string(),
        "State".to_string(),
        "count".to_string(),
    ];
    let mut state_choice = bare_type(TypeKind::Choice);
    state_choice.name = Some("State".to_string());
    state_choice.cases = vec![TypeCase {
        name_idx: 8,
        name: "State".to_string(),
        fields: vec![TypeField {
            name_idx: Some(10),
            name: Some("count".to_string()),
            ty: 0,
        }],
        unnamed: false,
    }];
    svc.types = TypeTable::from_raw(
        vec![
            bare_type(TypeKind::Int),
            bare_type(TypeKind::Time),
            bare_type(TypeKind::Duration),
            state_choice,
        ],
        Vec::new(),
    );
    svc.constants = vec![
        ConstantDef {
            ty: 0,
            value: ConstantValue::Immediate64(0i64.to_le_bytes()),
        },
        ConstantDef {
            ty: 2,
            value: ConstantValue::Immediate64(1_000_000i64.to_le_bytes()),
        },
    ];
    let f_start = FunctionDef {
        name: 1,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: Vec::new(),
        result_type: 3,
        capture_types: Vec::new(),
        register_types: vec![0, 3],
        code: vec![
            op_head(Opcode::Const, 0),
            0,
            0,
            op_head(Opcode::MakeCase, 1),
            1,
            3,
            0,
            0,
            op_head(Opcode::Ret, 0),
            1,
        ],
    };
    let f_ping = FunctionDef {
        name: 2,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![
            ParameterDef {
                ty: 3,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 1,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 0,
        capture_types: Vec::new(),
        register_types: vec![3, 1, 0],
        code: vec![op_head(Opcode::Const, 0), 2, 0, op_head(Opcode::Ret, 0), 2],
    };
    let f_tick = FunctionDef {
        name: 3,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: vec![
            ParameterDef {
                ty: 3,
                ownership: ParamOwnership::Owned,
            },
            ParameterDef {
                ty: 1,
                ownership: ParamOwnership::Owned,
            },
        ],
        result_type: 3,
        capture_types: Vec::new(),
        register_types: vec![3, 1],
        code: vec![op_head(Opcode::Ret, 0), 0],
    };
    let f_every = FunctionDef {
        name: 4,
        module: 0,
        kind: FunctionKind::Function,
        spec_code: false,
        parameters: Vec::new(),
        result_type: 2,
        capture_types: Vec::new(),
        register_types: vec![2],
        code: vec![op_head(Opcode::Const, 0), 0, 1, op_head(Opcode::Ret, 0), 0],
    };
    svc.functions = vec![f_start, f_ping, f_tick, f_every];
    svc.modules = vec![ModuleDef {
        name: 0,
        types: Vec::new(),
        functions: vec![0, 1, 2, 3],
        globals: Vec::new(),
        capability_mask: crate::CAPABILITY_MASK_ALL,
    }];
    svc.debug = vec![empty_debug(), empty_debug(), empty_debug(), empty_debug()];
    svc.services = vec![ServiceDef {
        module: 0,
        state_type: 3,
        start: 0,
        token_env: 5,
        tools: vec![ServiceTool {
            name: 6,
            function: 1,
            read_only: true,
            argument_types: Vec::new(),
            result_type: 0,
            description: 7,
            argument_names: Vec::new(),
        }],
        timers: vec![ServiceTimer {
            function: 2,
            interval: 3,
        }],
        shapes: Vec::new(),
    }];

    let bytes = write(&svc).expect("service bytecode writes and verifies");
    let loaded = load(&bytes).expect("service bytecode loads");
    let rewritten = write(&loaded).expect("service bytecode rewrites");
    assert_eq!(bytes, rewritten);
    let text = disassemble(&bytes).expect("service bytecode disassembles");
    assert!(
        text.contains(
            "services\n  S0 m0 t3 f0 s5 tools [(s6, f1, 1, [], t0, s7, [])] timers [(f2, f3)] shapes []\nend\n"
        ),
        "got:\n{text}"
    );
    let _ = SpecLine {
        file: NO_INDEX,
        start: 0,
        end: 0,
        text: 0,
    };
    let _ = ServiceShape {
        ty: 3,
        is_struct: true,
        unnamed: Vec::new(),
    };
}

#[test]
fn process_handles_preserve_message_types_and_reject_nested_authority() {
    let cap = |kind, parameters| TypeDef {
        capability: Some(kind),
        parameters,
        ..bare_type(TypeKind::Capability)
    };
    let mut file = empty_file();
    file.types = TypeTable::from_raw(
        vec![
            cap(Capability::ProcessId, vec![]),
            cap(Capability::Pid, vec![0]),
            TypeDef {
                parameters: vec![1],
                ..bare_type(TypeKind::List)
            },
            cap(Capability::Mailbox, vec![2]),
            cap(Capability::MonitorRef, vec![]),
        ],
        vec![],
    );
    let bytes = encode(&file).unwrap();
    let decoded = load(&bytes).unwrap();
    assert_eq!(decoded.types.get(3).parameters, [2]);
    assert_eq!(encode(&decoded).unwrap(), bytes);
    for i in [0, 4] {
        assert_eq!(
            decoded.types.abilities[i],
            crate::ABILITY_EQUAL | crate::ABILITY_HASH
        );
    }
    for forbidden in [
        Capability::Files,
        Capability::Processes,
        Capability::Random,
        Capability::Process,
    ] {
        file.types.items[0] = cap(forbidden, vec![]);
        let error = encode(&file).unwrap_err();
        assert!(format!("{error:?}").contains("unsafe process message type"));
    }
    file.types.items[0] = cap(Capability::Mailbox, vec![4]);
    assert!(encode(&file).is_err());
    file.types.items[0] = cap(Capability::Pid, vec![]);
    assert!(encode(&file).is_err());
    assert_eq!(Capability::from_u32(16), None);
    assert_eq!(Capability::from_u32(17), None);
}
