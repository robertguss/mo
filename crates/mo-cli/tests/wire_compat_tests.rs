#![forbid(unsafe_code)]

use std::process::Command;

use mo_bytecode::{NO_INDEX, TypeDef, TypeKind, types::TypeTable};
use mo_heap::{Heap, saved};

const COMPAT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/compat/");

#[test]
fn v04_bytecode_rejected_while_v090_recording_replays_and_rewinds() {
    let mo = env!("CARGO_BIN_EXE_mo");
    let bytecode = format!("{COMPAT}mobc_v04.bc");
    let output = Command::new(mo).args(["run", &bytecode]).output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("E1404"), "{stderr}");

    let trace = format!("{COMPAT}motr_v02.motrace");
    let output = Command::new(mo)
        .args(["replay", &trace, "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains("\"verdict\":\"reproduced\""), "{report}");
    assert!(report.contains("\"events_consumed\":1"), "{report}");

    let output = Command::new(mo)
        .args(["rewind", &trace, "--step", "1", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains("\"function\":\"Main.main\""), "{report}");
    assert!(report.contains("\"step\":1"), "{report}");
}

#[test]
fn decimal_saved_by_v090_decodes_and_reencodes_without_wire_changes() {
    let saved = include_bytes!("../../../tests/compat/mosv_v01.bin");
    let decimal = TypeDef {
        kind: TypeKind::Decimal,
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
    let types = TypeTable::finish(vec![decimal], Vec::new()).unwrap();
    let heap = Heap::new(4096);
    let value = saved::decode_value(&heap, &types, 0, saved).unwrap();
    assert_eq!(value.as_decimal(), 17_000_000_000_000_000_001);
    let mut encoded = Vec::new();
    saved::encode_value(&types, 0, &value, &mut encoded).unwrap();
    assert_eq!(&encoded, saved);
}
