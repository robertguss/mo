#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mo-diff-receipt-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[test]
fn diff_alarms_on_spec_deleted_and_spec_relaxed_with_old_forbids_proof() {
    let dir = temp_dir("specs");
    let v1_dir = dir.join("v1");
    let v2_dir = dir.join("v2");
    let v3_dir = dir.join("v3");
    let v4_dir = dir.join("v4");
    for d in [&v1_dir, &v2_dir, &v3_dir, &v4_dir] {
        std::fs::create_dir_all(d).expect("mkdir");
    }

    let base = r#"module Main
expose clamp

fn clamp(n: Int) : Int
  promise "bounded"
    result >= 0 and result <= 10
    allows n: 5, result: 5
    forbids n: 5, result: 20
  end
  examples
    clamp(5) == 5
    clamp(20) == 10
  end
  if n < 0: 0 else if n > 10: 10 else: n
end

test "smoke"
  assert clamp(3) == 3
end
"#;
    let v1 = v1_dir.join("main.mo");
    std::fs::write(&v1, base).expect("write v1");

    let v2 = v2_dir.join("main.mo");
    let relaxed = base
        .replace("result >= 0 and result <= 10", "result >= 0")
        .replace("forbids n: 5, result: 20", "forbids n: 5, result: -1");
    std::fs::write(&v2, &relaxed).expect("write v2");

    let out = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &v1.display().to_string(),
            &v2.display().to_string(),
        ])
        .output()
        .expect("run mo diff relaxed");
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected exit 3 on spec_relaxed"
    );
    let j = String::from_utf8_lossy(&out.stdout);
    assert!(j.contains("\"kind\":\"spec_relaxed\""), "{j}");
    assert!(
        j.contains("accepts previously forbidden anchor"),
        "expected OLD forbids proof against edited NEW promise: {j}"
    );

    let v3 = v3_dir.join("main.mo");
    let deleted = base
        .replace("    forbids n: 5, result: 20\n", "")
        .replace("    clamp(20) == 10\n", "")
        .replace("test \"smoke\"\n  assert clamp(3) == 3\nend\n", "");
    std::fs::write(&v3, &deleted).expect("write v3");

    let out_del = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &v1.display().to_string(),
            &v3.display().to_string(),
        ])
        .output()
        .expect("run mo diff deleted");
    assert_eq!(out_del.status.code(), Some(3));
    let jdel = String::from_utf8_lossy(&out_del.stdout);
    assert!(jdel.contains("\"kind\":\"spec_deleted\""), "{jdel}");
    assert!(
        jdel.contains("forbids anchor was removed or altered"),
        "{jdel}"
    );
    assert!(jdel.contains("example was removed or altered"), "{jdel}");
    assert!(jdel.contains("test `smoke` was removed"), "{jdel}");

    let allow = Command::new(mo_bin())
        .args([
            "diff",
            "--allow-alarms",
            &v1.display().to_string(),
            &v3.display().to_string(),
        ])
        .output()
        .expect("run mo diff --allow-alarms");
    assert!(allow.status.success());

    let v4 = v4_dir.join("main.mo");
    let strengthened = base.replace(
        "    result >= 0 and result <= 10\n",
        "    result >= 0 and result <= 10\n    result <= 100\n",
    );
    std::fs::write(&v4, &strengthened).expect("write v4");
    let out_strong = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &v1.display().to_string(),
            &v4.display().to_string(),
        ])
        .output()
        .expect("run mo diff strengthened");
    assert_eq!(
        out_strong.status.code(),
        Some(0),
        "strictly additive condition must not alarm: {}",
        String::from_utf8_lossy(&out_strong.stdout)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_alarms_on_wire_schema_breaking_and_public_api_breaking() {
    let dir = temp_dir("wire");
    let v1_dir = dir.join("v1");
    let v2_dir = dir.join("v2");
    for d in [&v1_dir, &v2_dir] {
        std::fs::create_dir_all(d).expect("mkdir");
    }

    let v1 = v1_dir.join("main.mo");
    std::fs::write(
        &v1,
        r#"module Main
expose User(..), Role(..), greet

struct User
  id: Int as "user_id"
  bio: Option(Text)
end

enum Role
  Admin
  Member
end

fn greet(u: User) : Int
  u.id
end
"#,
    )
    .expect("write v1");

    let v2 = v2_dir.join("main.mo");
    std::fs::write(
        &v2,
        r#"module Main
expose User(..), Role(..), greet

struct User
  id: Int as "uid"
  bio: Text
end

enum Role
  Admin
end

fn greet(u: User) : Text
  u.bio
end
"#,
    )
    .expect("write v2");

    let out = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &v1.display().to_string(),
            &v2.display().to_string(),
        ])
        .output()
        .expect("run mo diff wire");
    assert_eq!(out.status.code(), Some(3));
    let j = String::from_utf8_lossy(&out.stdout);
    assert!(j.contains("\"kind\":\"wire_schema_breaking\""), "{j}");
    assert!(j.contains("user_id"), "{j}");
    assert!(j.contains("narrowed from optional to required"), "{j}");
    assert!(j.contains("Member"), "{j}");
    assert!(j.contains("\"kind\":\"public_api_breaking\""), "{j}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_alarms_on_unverified_migration_and_clears_with_valid_migrate_rehearsal() {
    let dir = temp_dir("migrate");
    let v1_dir = dir.join("v1");
    let v2_dir = dir.join("v2");
    for d in [&v1_dir, &v2_dir] {
        std::fs::create_dir_all(d).expect("mkdir");
    }

    let v1 = v1_dir.join("main.mo");
    std::fs::write(
        &v1,
        r#"module Main

struct StateV1
  count: Int
end

durable actor Main
  state StateV1 = StateV1(count: 1)
  calls read
end

fn read(s: StateV1, _now: Time) : Int
  s.count
end
"#,
    )
    .expect("write v1");

    let v2 = v2_dir.join("main.mo");
    std::fs::write(
        &v2,
        r#"module Main
use UpgradeOld

struct StateV2
  count: Int
  label: Text
end

durable actor Main
  state StateV2 = StateV2(count: 1, label: "init")
  calls read
end

fn read(s: StateV2, _now: Time) : Int
  s.count
end

fn migrate_v2(old: UpgradeOld.StateV1) : StateV2
  StateV2(count: old.count, label: "migrated")
end

fn bad_migrate(_old: UpgradeOld.StateV1) : StateV2
  stop "boom"
end
"#,
    )
    .expect("write v2");

    let no_mig = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &v1.display().to_string(),
            &v2.display().to_string(),
        ])
        .output()
        .expect("run mo diff without --migrate");
    assert_eq!(no_mig.status.code(), Some(3));
    let j_no = String::from_utf8_lossy(&no_mig.stdout);
    assert!(j_no.contains("\"kind\":\"migration_unverified\""), "{j_no}");

    let bad_mig = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            "--migrate",
            "Main.bad_migrate",
            &v1.display().to_string(),
            &v2.display().to_string(),
        ])
        .output()
        .expect("run mo diff with failing --migrate");
    assert_eq!(bad_mig.status.code(), Some(3));
    let j_bad = String::from_utf8_lossy(&bad_mig.stdout);
    assert!(
        j_bad.contains("\"kind\":\"migration_unverified\""),
        "{j_bad}"
    );

    let ok_mig = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            "--migrate",
            "Main.migrate_v2",
            &v1.display().to_string(),
            &v2.display().to_string(),
        ])
        .output()
        .expect("run mo diff with valid --migrate");
    let j_ok = String::from_utf8_lossy(&ok_mig.stdout);
    assert_eq!(
        ok_mig.status.code(),
        Some(0),
        "valid --migrate with unchanged external actor calls must exit 0: {j_ok}"
    );
    assert!(
        !j_ok.contains("\"kind\":\"migration_unverified\""),
        "valid --migrate must clear migration_unverified: {j_ok}"
    );
    assert!(j_ok.contains("\"alarms\":[]"), "{j_ok}");
    assert!(j_ok.contains("\"verified\":true"), "{j_ok}");

    let empty_data = dir.join("empty-data");
    std::fs::create_dir_all(&empty_data).expect("mkdir empty-data");
    let empty_mig = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            "--data",
            &empty_data.display().to_string(),
            "--migrate",
            "Main.migrate_v2",
            &v1.display().to_string(),
            &v2.display().to_string(),
        ])
        .output()
        .expect("run mo diff with empty --data dir");
    assert_eq!(empty_mig.status.code(), Some(3));
    assert!(
        !empty_data.join("service.sqlite").exists(),
        "read-only mo diff --data MUST NOT create service.sqlite on disk"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_receipt_emits_deterministic_counts_sha256_and_verdict() {
    let dir = temp_dir("receipt");
    let file = dir.join("main.mo");
    std::fs::write(
        &file,
        r#"module Main

fn double(n: Int) : Int
  promise "bounded"
    result >= 0
    allows n: 2, result: 3
    forbids n: 2, result: -1
  end
  examples
    double(-1) == 0
    double(0) == 1
    double(3) == 4
    double(1000) == 1001
    double(1001) == 0
  end
  if n < 0 or n > 1000: 0 else: n + 1
end

test "double works"
  assert double(4) == 5
end
"#,
    )
    .expect("write main.mo");

    let run1 = Command::new(mo_bin())
        .args(["test", "--receipt", "--json", &file.display().to_string()])
        .output()
        .expect("run mo test --receipt --json #1");
    assert!(run1.status.success());
    let run2 = Command::new(mo_bin())
        .args(["test", "--receipt", "--json", &file.display().to_string()])
        .output()
        .expect("run mo test --receipt --json #2");
    assert!(run2.status.success());

    let j1 = String::from_utf8_lossy(&run1.stdout);
    let j2 = String::from_utf8_lossy(&run2.stdout);
    let rec1 = j1
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("receipt line 1");
    let rec2 = j2
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("receipt line 2");
    assert_eq!(rec1, rec2, "receipt must be deterministic across runs");
    assert!(rec1.contains("\"verdict\":\"PASS\""), "{rec1}");
    assert!(
        rec1.contains("\"examples\":{\"passed\":5,\"total\":5}"),
        "{rec1}"
    );
    assert!(
        rec1.contains("\"promises\":{\"passed\":1,\"total\":1}"),
        "{rec1}"
    );
    assert!(
        rec1.contains("\"anchors\":{\"passed\":2,\"total\":2}"),
        "{rec1}"
    );
    assert!(
        rec1.contains("\"white_box_tests\":{\"passed\":1,\"total\":1}"),
        "{rec1}"
    );
    assert!(
        rec1.contains("\"black_box_tests\":{\"passed\":0,\"total\":0}"),
        "{rec1}"
    );
    assert!(rec1.contains("\"vacuity_warnings\":0"), "{rec1}");

    let txt = Command::new(mo_bin())
        .args(["test", "--receipt", &file.display().to_string()])
        .output()
        .expect("run mo test --receipt text");
    assert!(txt.status.success());
    let tstdout = String::from_utf8_lossy(&txt.stdout);
    assert!(
        tstdout.contains("--- MO VERIFICATION RECEIPT ---"),
        "{tstdout}"
    );
    assert!(tstdout.contains("verdict: PASS"), "{tstdout}");
    assert!(
        tstdout.contains("examples: 5/5 | promises: 1/1 | anchors: 2/2"),
        "{tstdout}"
    );

    let mut_out = Command::new(mo_bin())
        .args([
            "test",
            "--mutants",
            "--receipt",
            "--json",
            &file.display().to_string(),
        ])
        .output()
        .expect("run mo test --mutants --receipt --json");
    assert!(mut_out.status.success());
    let mj = String::from_utf8_lossy(&mut_out.stdout);
    let mrec = mj
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("mutant receipt line");
    assert!(mrec.contains("\"scope\":\"all\""), "{mrec}");
    assert!(mrec.contains("\"survived\":0"), "{mrec}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_adversarial_bypasses_false_positives_black_box_and_canonical_receipt_sha() {
    let dir = temp_dir("adversarial");
    let helper_v1 = dir.join("helper-v1");
    let helper_v2 = dir.join("helper-v2");
    std::fs::create_dir_all(&helper_v1).expect("mkdir");
    std::fs::create_dir_all(&helper_v2).expect("mkdir");
    std::fs::write(
        helper_v1.join("main.mo"),
        r#"module Main
expose clamp

max_limit = 10

fn clamp(n: Int) : Int
  promise "bounded"
    result <= max_limit
    allows n: 5, result: 5
    forbids n: 5, result: 20
  end
  if n > max_limit: max_limit else: n
end
"#,
    )
    .expect("write helper v1");
    std::fs::write(
        helper_v2.join("main.mo"),
        r#"module Main
expose clamp

max_limit = 1000

fn clamp(n: Int) : Int
  promise "bounded"
    result <= max_limit
    allows n: 5, result: 5
    forbids n: 5, result: 2000
  end
  if n > 10: 10 else: n
end
"#,
    )
    .expect("write helper v2");
    let h_out = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &helper_v1.join("main.mo").display().to_string(),
            &helper_v2.join("main.mo").display().to_string(),
        ])
        .output()
        .expect("helper relaxation diff");
    assert_eq!(h_out.status.code(), Some(3));
    let hj = String::from_utf8_lossy(&h_out.stdout);
    assert!(
        hj.contains("\"kind\":\"spec_relaxed\"")
            && hj.contains("accepts previously forbidden anchor"),
        "constant relaxation must be caught by OLD forbids: {hj}"
    );
    assert!(
        hj.contains("\"kind\":\"spec_deleted\""),
        "swapped forbids anchor must trigger spec_deleted: {hj}"
    );

    let cap_v1 = dir.join("cap-v1");
    let cap_v2 = dir.join("cap-v2");
    let cap_v3 = dir.join("cap-v3");
    for d in [&cap_v1, &cap_v2, &cap_v3] {
        std::fs::create_dir_all(d).expect("mkdir");
    }
    std::fs::write(
        cap_v1.join("main.mo"),
        r#"module Main
fn main(_f: Files, net: Network)
  _a = net.allow_hosts(["api.github.com:443"])
  Unit
end
"#,
    )
    .expect("write cap v1");
    std::fs::write(
        cap_v2.join("main.mo"),
        r#"module Main
fn main(_f: ReadFiles, net: Network)
  _a = net.allow_hosts(["api.github.com:443"])
  Unit
end
"#,
    )
    .expect("write cap v2");
    let cap_narrow = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &cap_v1.join("main.mo").display().to_string(),
            &cap_v2.join("main.mo").display().to_string(),
        ])
        .output()
        .expect("Files -> ReadFiles narrowing must not alarm");
    assert_eq!(
        cap_narrow.status.code(),
        Some(0),
        "narrowing Files -> ReadFiles must exit 0: {}",
        String::from_utf8_lossy(&cap_narrow.stdout)
    );
    std::fs::write(
        cap_v3.join("main.mo"),
        r#"module Main
fn main(_f: Files, net: Network)
  _a = net.allow_hosts(["api.github.com:443"])
  _b = net.allow_hosts(["evil.example:80"])
  Unit
end
"#,
    )
    .expect("write cap v3");
    let cap_add_wide = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &cap_v1.join("main.mo").display().to_string(),
            &cap_v3.join("main.mo").display().to_string(),
        ])
        .output()
        .expect("adding wider allow_hosts while keeping old one must alarm");
    assert_eq!(cap_add_wide.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&cap_add_wide.stdout).contains("\"kind\":\"capability_widened\""),
        "{}",
        String::from_utf8_lossy(&cap_add_wide.stdout)
    );

    let wire_v1 = dir.join("wire-v1");
    let wire_v2 = dir.join("wire-v2");
    let wire_v3 = dir.join("wire-v3");
    for d in [&wire_v1, &wire_v2, &wire_v3] {
        std::fs::create_dir_all(d).expect("mkdir");
    }
    std::fs::write(
        wire_v1.join("main.mo"),
        r#"module Main
expose Response(..), OpaqueHandle

struct Address
  city: Text
end

struct Response
  id: Int
  addr: Address
end

struct OpaqueHandle
  secret: Int
end
"#,
    )
    .expect("write wire v1");
    std::fs::write(
        wire_v2.join("main.mo"),
        r#"module Main
expose Response(..), OpaqueHandle

struct Address
  city: Text
end

struct Response
  id: Int
  addr: Address
end

struct OpaqueHandle
  secret_v2: Text
end
"#,
    )
    .expect("write wire v2");
    let opaque_ok = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &wire_v1.join("main.mo").display().to_string(),
            &wire_v2.join("main.mo").display().to_string(),
        ])
        .output()
        .expect("opaque private field edit must not trigger wire_schema_breaking");
    assert_eq!(
        opaque_ok.status.code(),
        Some(0),
        "opaque struct internal edit must exit 0: {}",
        String::from_utf8_lossy(&opaque_ok.stdout)
    );
    std::fs::write(
        wire_v3.join("main.mo"),
        r#"module Main
expose Response(..), OpaqueHandle

struct Address
  town: Text
end

struct Response
  id: Option(Int)
  addr: Address
end

struct OpaqueHandle
  secret: Int
end
"#,
    )
    .expect("write wire v3");
    let nested_wire = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &wire_v1.join("main.mo").display().to_string(),
            &wire_v3.join("main.mo").display().to_string(),
        ])
        .output()
        .expect("nested non-exposed wire struct and required->optional must alarm");
    assert_eq!(nested_wire.status.code(), Some(3));
    let nwj = String::from_utf8_lossy(&nested_wire.stdout);
    assert!(nwj.contains("Main.Address"), "{nwj}");
    assert!(nwj.contains("required to optional"), "{nwj}");

    let multi_v1 = dir.join("multi-v1");
    let multi_v2 = dir.join("multi-v2");
    std::fs::create_dir_all(&multi_v1).expect("mkdir");
    std::fs::create_dir_all(&multi_v2).expect("mkdir");
    std::fs::write(
        multi_v1.join("alpha.mo"),
        "module Alpha\nexpose A\nstruct AState\n  n: Int\nend\ndurable actor A\n  state AState = AState(n: 0)\n  calls get_a\nend\nfn get_a(s: AState, _now: Time) : Int\n  s.n\nend\n",
    )
    .expect("write alpha v1");
    std::fs::write(
        multi_v1.join("beta.mo"),
        "module Beta\nexpose B\nstruct BState\n  m: Int\nend\ndurable actor B\n  state BState = BState(m: 0)\n  calls get_b\nend\nfn get_b(s: BState, _now: Time) : Int\n  s.m\nend\n",
    )
    .expect("write beta v1");
    std::fs::write(
        multi_v1.join("main.mo"),
        "module Main\nuse Alpha\nuse Beta\nfn main(_a: Alpha.A, _b: Beta.B)\n  Unit\nend\n",
    )
    .expect("write multi v1");
    std::fs::write(
        multi_v2.join("alpha.mo"),
        "module Alpha\nexpose A\nstruct AState\n  n: Int\n  extra: Text\nend\ndurable actor A\n  state AState = AState(n: 0, extra: \"\")\n  calls get_a\nend\nfn get_a(s: AState, _now: Time) : Int\n  s.n\nend\n",
    )
    .expect("write alpha v2");
    std::fs::write(
        multi_v2.join("beta.mo"),
        "module Beta\nexpose B\nstruct BState\n  m: Int\nend\ndurable actor B\n  state BState = BState(m: 0)\n  calls get_b\nend\nfn get_b(s: BState, _now: Time) : Int\n  s.m\nend\n",
    )
    .expect("write beta v2");
    std::fs::write(
        multi_v2.join("main.mo"),
        "module Main\nuse Alpha\nuse Beta\nfn main(_a: Alpha.A, _b: Beta.B)\n  Unit\nend\n",
    )
    .expect("write multi v2");
    let multi_out = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &multi_v1.join("main.mo").display().to_string(),
            &multi_v2.join("main.mo").display().to_string(),
        ])
        .output()
        .expect("multi-durable-actor schema change must alarm");
    assert_eq!(
        multi_out.status.code(),
        Some(3),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&multi_out.stdout),
        String::from_utf8_lossy(&multi_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&multi_out.stdout).contains("\"kind\":\"migration_unverified\""),
        "{}",
        String::from_utf8_lossy(&multi_out.stdout)
    );

    let bb_v1 = dir.join("bb-v1");
    let bb_v2 = dir.join("bb-v2");
    std::fs::create_dir_all(&bb_v1).expect("mkdir");
    std::fs::create_dir_all(&bb_v2).expect("mkdir");
    let mod_src = "module Ledger\nexpose add\nfn add(a: Int, b: Int) : Int\n  a + b\nend\n";
    std::fs::write(bb_v1.join("ledger.mo"), mod_src).expect("write ledger v1");
    std::fs::write(
        bb_v1.join("ledger_test.mo"),
        "module LedgerTest\nuse Ledger\ntest \"bb\"\n  assert Ledger.add(1, 2) == 3\nend\n",
    )
    .expect("write ledger_test v1");
    std::fs::write(bb_v2.join("ledger.mo"), mod_src).expect("write ledger v2");
    let bb_diff = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            &bb_v1.join("ledger.mo").display().to_string(),
            &bb_v2.join("ledger.mo").display().to_string(),
        ])
        .output()
        .expect("deleting *_test.mo must trigger spec_deleted");
    assert_eq!(bb_diff.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&bb_diff.stdout).contains("\"kind\":\"spec_deleted\""),
        "{}",
        String::from_utf8_lossy(&bb_diff.stdout)
    );

    let r_abs = Command::new(mo_bin())
        .args([
            "test",
            "--receipt",
            "--json",
            &bb_v1.join("ledger.mo").display().to_string(),
        ])
        .output()
        .expect("receipt abs path");
    let r_rel = Command::new(mo_bin())
        .current_dir(&bb_v1)
        .args(["test", "--receipt", "--json", "./ledger.mo"])
        .output()
        .expect("receipt rel path");
    assert!(r_abs.status.success() && r_rel.status.success());
    let sha_from = |out: &[u8]| -> String {
        let s = String::from_utf8_lossy(out);
        let line = s
            .lines()
            .find(|l| l.contains("\"record\":\"receipt\""))
            .expect("receipt line");
        line.split_once("\"sha256\":\"")
            .expect("sha")
            .1
            .split('"')
            .next()
            .expect("end")
            .to_string()
    };
    assert_eq!(sha_from(&r_abs.stdout), sha_from(&r_rel.stdout));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_migrate_against_populated_data_store_verifies_and_catches_broken_migrator() {
    let dir = temp_dir("mig-data-store");
    let v1_dir = dir.join("v1");
    let v2_dir = dir.join("v2");
    let data_dir = dir.join("data");
    for d in [&v1_dir, &v2_dir, &data_dir] {
        std::fs::create_dir_all(d).expect("mkdir");
    }

    let v1_file = v1_dir.join("main.mo");
    let v2_file = v2_dir.join("main.mo");
    std::fs::write(
        &v1_file,
        r#"module Main

struct S
  n: Int
end

durable actor Store
  state S = S(n: 5)
  calls get
end

fn get(s: S, _now: Time) : Int
  s.n
end
"#,
    )
    .expect("write v1");
    std::fs::write(
        &v2_file,
        r#"module Main
use UpgradeOld

struct S
  n: Int
  label: Text
end

durable actor Store
  state S = S(n: 0, label: "init")
  calls get
end

fn get(s: S, _now: Time) : Int
  s.n
end

fn migrate_s(old: UpgradeOld.S) : S
  S(n: old.n * 2, label: "migrated")
end

fn bad_migrate(_old: UpgradeOld.S) : S
  stop "migrator defect"
end
"#,
    )
    .expect("write v2");

    let mut store = mo_service::store::ServiceStore::open(Some(&data_dir.join("service.sqlite")))
        .expect("open migration store");
    let (bundle, source) = mo_service::binary::bundle::write_bundle(
        "main.mo",
        &[mo_service::binary::bundle::BundleFile {
            path: "main.mo".to_string(),
            content: std::fs::read(&v1_file).expect("read v1"),
        }],
    )
    .expect("bundle");
    let (context, context_digest) =
        mo_service::binary::compile_context::write_compile_context("", &[], None).expect("context");
    let mut sources = mo_base::SourceMap::new();
    let mut diags = mo_base::DiagBag::new();
    let load_opts = mo_check::LoadOptions {
        library: mo_check::LibraryMode::Embedded {
            library: mo_check::default_embedded_library(),
            entry_root: mo_check::default_library_root(),
        },
        upgrade: false,
        syntax_arena_limit: mo_def::limits::MO_CLI_CHECK_SIZE as usize,
    };
    let mods = mo_check::load_program_bytes(
        &mut sources,
        v1_file.as_os_str().as_encoded_bytes(),
        &load_opts,
        &mut diags,
    )
    .expect("load v1");
    let checked = mo_check::check_program(Some(&sources), mods, &mut diags).expect("check v1");
    let lowered = mo_lower::lower_services(&checked, Some(&sources), &mut diags).expect("lower v1");
    let wire = mo_codegen::compile_services(
        &lowered.arena,
        &lowered.program,
        Some(&lowered.services),
        &mut diags,
    )
    .expect("compile v1");
    let bc = mo_bytecode::load(&wire).expect("bc v1");
    let img = mo_vm::Image::init(bc, mo_vm::Limits::default()).expect("img v1");
    let svc_def = &img.file().services[0];
    let mut proc = mo_vm::Process::new(
        &img,
        mo_vm::Limits::default(),
        mo_host::HostContext::stdio(Vec::new(), Vec::new()),
    );
    let init_val = match proc.call_with_budget(svc_def.start, Vec::new(), 100_000).0 {
        mo_vm::Outcome::Returned(v) => Some(v),
        _ => None,
    }
    .expect("start outcome");
    let mut state_bytes = Vec::new();
    mo_heap::saved::encode_value(
        &img.file().types,
        svc_def.state_type,
        &init_val,
        &mut state_bytes,
    )
    .expect("encode init state");
    let mut schema_buf = Vec::new();
    mo_heap::saved::write_schema(&img.file().types, svc_def.state_type, &mut schema_buf)
        .expect("write schema");
    let schema = mo_service::binary::sha256_bytes(&schema_buf);
    let prog_rec = mo_service::store::programs::StoredProgram {
        ordinal: 0,
        source,
        image: img.file().program_checksum,
        build: [0u8; 32],
        schema,
        bundle,
        context,
        context_digest,
    };
    let snap_rec = mo_service::store::StoreRecord {
        kind: mo_service::store::StoreRecordKind::State,
        sequence: 0,
        image: img.file().program_checksum,
        bytes: state_bytes,
    };
    store
        .record_program(&prog_rec, &snap_rec)
        .expect("record v1 program");
    drop(store);

    let ok_mig = Command::new(mo_bin())
        .args([
            "diff",
            "--migrate",
            "Main.migrate_s",
            "--data",
            &data_dir.display().to_string(),
            "--json",
            &v1_file.display().to_string(),
            &v2_file.display().to_string(),
        ])
        .output()
        .expect("mo diff --migrate Main.migrate_s --data --json");
    let ok_stdout = String::from_utf8_lossy(&ok_mig.stdout);
    assert_eq!(
        ok_mig.status.code(),
        Some(0),
        "valid migrator against populated store must exit 0: stdout={ok_stdout} stderr={}",
        String::from_utf8_lossy(&ok_mig.stderr)
    );
    assert!(ok_stdout.contains("\"verified\":true"), "{ok_stdout}");
    assert!(ok_stdout.contains("\"alarms\":[]"), "{ok_stdout}");
    assert!(!ok_stdout.contains("could not read store"), "{ok_stdout}");

    let bad_mig = Command::new(mo_bin())
        .args([
            "diff",
            "--migrate",
            "Main.bad_migrate",
            "--data",
            &data_dir.display().to_string(),
            "--json",
            &v1_file.display().to_string(),
            &v2_file.display().to_string(),
        ])
        .output()
        .expect("mo diff --migrate Main.bad_migrate --data --json");
    let bad_stdout = String::from_utf8_lossy(&bad_mig.stdout);
    assert_eq!(
        bad_mig.status.code(),
        Some(3),
        "broken migrator against populated store must exit 3: stdout={bad_stdout} stderr={}",
        String::from_utf8_lossy(&bad_mig.stderr)
    );
    assert!(
        bad_stdout.contains("\"kind\":\"migration_unverified\""),
        "{bad_stdout}"
    );
    assert!(!bad_stdout.contains("\"verified\":true"), "{bad_stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_receipt_reports_standalone_chaos_code_swaps_and_lockfile_integrity() {
    let dir = temp_dir("receipt-integrity");
    let main_file = dir.join("main.mo");
    std::fs::write(
        &main_file,
        r#"module Main
use Process

enum Cmd
  Inc(n: Int)
  Read(reply: Pid(Int))
  Done(reply: Pid(Unit))
end

fn counter_loop(inbox: Mailbox(Cmd), start: Int) : Unit
  var cur = start
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.Message(Inc(n: x))):
        cur = cur + x
      Ok(Process.Message(Read(reply: r))):
        case r.send(cur)
          Ok(_): Unit
          Error(_): Unit
        end
      Ok(Process.Message(Done(reply: r))):
        case r.send(Unit)
          Ok(_): Unit
          Error(_): Unit
        end
        running = false
      Ok(Process.CodeSwap):
        case Process.swap(inbox, counter_loop, cur)
          Ok(_): running = false
          Error(_): running = false
        end
      else:
        running = false
    end
  end
end

test "actor under sim"
  procs = Processes.simulated(1)
  counter = Process.spawn[Cmd](procs, fn(inbox)
    counter_loop(inbox, 0)
  end) or stop "spawn"
  for i in 1..6
    case counter.send(Inc(n: i))
      Ok(_): Unit
      Error(_): stop "send"
    end
  end
  total = Process.ask(procs, counter, 5.seconds, fn(r) Read(reply: r) end) or stop "read"
  assert total == 15
  assert Process.ask(procs, counter, 5.seconds, fn(r) Done(reply: r) end) == Ok(Unit)
end

test "files under chaos"
  files = Files.in_memory({"a.txt": "init"})
  case files.read_text("a.txt")
    Ok(_): Unit
    Error(_): Unit
  end
  assert true
end
"#,
    )
    .expect("write main.mo");

    let sha_from = |out: &[u8]| -> String {
        let s = String::from_utf8_lossy(out);
        let line = s
            .lines()
            .find(|l| l.contains("\"record\":\"receipt\""))
            .expect("receipt line");
        line.split_once("\"sha256\":\"")
            .expect("sha")
            .1
            .split('"')
            .next()
            .expect("end")
            .to_string()
    };

    let chaos_json = Command::new(mo_bin())
        .args([
            "test",
            "--chaos",
            "--seed",
            "7",
            "--chaos-runs",
            "6",
            "--receipt",
            "--json",
            &main_file.display().to_string(),
        ])
        .output()
        .expect("run mo test --chaos --receipt --json");
    let cj = String::from_utf8_lossy(&chaos_json.stdout);
    assert!(
        chaos_json.status.success(),
        "stdout={cj} stderr={}",
        String::from_utf8_lossy(&chaos_json.stderr)
    );
    assert!(
        cj.contains("\"chaos\":{\"seed\":7,\"runs\":12,\"faults\":"),
        "expected standalone chaos telemetry in JSON receipt: {cj}"
    );
    assert!(
        cj.contains("\"lockfile\":{\"status\":\"missing\",\"sha256\":null}"),
        "expected missing lockfile in JSON receipt: {cj}"
    );
    let sha_no_lock = sha_from(&chaos_json.stdout);

    let chaos_text = Command::new(mo_bin())
        .args([
            "test",
            "--chaos",
            "--seed",
            "7",
            "--chaos-runs",
            "2",
            "--receipt",
            &main_file.display().to_string(),
        ])
        .output()
        .expect("run mo test --chaos --receipt");
    let ct = String::from_utf8_lossy(&chaos_text.stdout);
    assert!(chaos_text.status.success(), "stdout={ct}");
    assert!(ct.contains("chaos: seed=7 runs=4 faults="), "{ct}");
    assert!(ct.contains("lockfile: missing"), "{ct}");

    let sim_json = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-code-swaps",
            "--sim-runs",
            "20",
            "--seed",
            "11",
            "--receipt",
            "--json",
            &main_file.display().to_string(),
        ])
        .output()
        .expect("run mo test --sim --sim-code-swaps --receipt --json");
    let sj = String::from_utf8_lossy(&sim_json.stdout);
    assert!(
        sim_json.status.success(),
        "stdout={sj} stderr={}",
        String::from_utf8_lossy(&sim_json.stderr)
    );
    let receipt_line = sj
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("sim receipt line");
    let swaps_str = receipt_line
        .split_once("\"code_swaps\":")
        .expect("code_swaps field")
        .1
        .split(['}', ','])
        .next()
        .expect("code_swaps value");
    let swaps: u64 = swaps_str.parse().expect("parse code_swaps");
    assert!(
        swaps > 0,
        "expected injected code_swaps > 0 in sim receipt: {receipt_line}"
    );

    std::fs::write(dir.join("mo.toml"), "[package]\nname = \"demo\"\n").expect("write mo.toml");
    std::fs::write(dir.join("mo.lock"), "v1-lock-contents\n").expect("write mo.lock v1");
    let lock_v1 = Command::new(mo_bin())
        .args([
            "test",
            "--receipt",
            "--json",
            &main_file.display().to_string(),
        ])
        .output()
        .expect("receipt with mo.lock v1");
    assert!(lock_v1.status.success());
    let lv1 = String::from_utf8_lossy(&lock_v1.stdout);
    assert!(
        lv1.contains("\"lockfile\":{\"status\":\"present\",\"sha256\":\""),
        "{lv1}"
    );
    let sha_v1 = sha_from(&lock_v1.stdout);
    assert_ne!(
        sha_v1, sha_no_lock,
        "presence of mo.lock must change receipt sha256"
    );

    std::fs::write(dir.join("mo.lock"), "v2-lock-contents\n").expect("write mo.lock v2");
    let lock_v2 = Command::new(mo_bin())
        .args([
            "test",
            "--receipt",
            "--json",
            &main_file.display().to_string(),
        ])
        .output()
        .expect("receipt with mo.lock v2");
    assert!(lock_v2.status.success());
    let sha_v2 = sha_from(&lock_v2.stdout);
    assert_ne!(
        sha_v2, sha_v1,
        "mutating mo.lock must change receipt sha256"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn separate_migration_module_stays_clean_for_check_test_and_diff() {
    let dir = temp_dir("separate-migration-module");
    let v1_dir = dir.join("v1");
    let v2_dir = dir.join("v2");
    let v2_mig_dir = v2_dir.join("migrations");
    std::fs::create_dir_all(&v1_dir).expect("create v1 dir");
    std::fs::create_dir_all(&v2_mig_dir).expect("create v2 migrations dir");

    let v1_file = v1_dir.join("app.mo");
    std::fs::write(
        &v1_file,
        r#"module App

struct State
  count: Int
end

durable actor Counter
  state State = State(count: 0)
  calls inc, read
end

fn inc(s: State, _now: Time) : (State, Int)
  next = State(count: s.count + 1)
  (next, next.count)
end

fn read(s: State, _now: Time) : Int
  s.count
end
"#,
    )
    .expect("write v1 app.mo");

    let v2_file = v2_dir.join("app.mo");
    std::fs::write(
        &v2_file,
        r#"module App
expose State(..)

struct State
  count: Int
  label: Text
end

durable actor Counter
  state State = State(count: 0, label: "init")
  calls inc, read
end

fn inc(s: State, _now: Time) : (State, Int)
  next = State(count: s.count + 1, label: s.label)
  (next, next.count)
end

fn read(s: State, _now: Time) : Int
  s.count
end

test "v2 app standalone"
  c = Actor.start(Counter)
  assert c.inc == 1
  assert c.read == 1
end
"#,
    )
    .expect("write v2 app.mo");

    std::fs::write(
        v2_mig_dir.join("v2.mo"),
        r#"module Migrations.V2
use App
use UpgradeOld

fn migrate(old: UpgradeOld.State) : App.State
  App.State(count: old.count, label: "migrated")
end

test "migrates v1 state to v2"
  old = UpgradeOld.State(count: 41)
  migrated = migrate(old)
  assert migrated.count == 41
  assert migrated.label == "migrated"
end
"#,
    )
    .expect("write v2/migrations/v2.mo");

    let standalone_check = Command::new(mo_bin())
        .args(["check", &v2_file.display().to_string()])
        .output()
        .expect("standalone mo check");
    assert!(
        standalone_check.status.success(),
        "standalone mo check must pass: {}",
        String::from_utf8_lossy(&standalone_check.stderr)
    );

    let standalone_test = Command::new(mo_bin())
        .args(["test", &v2_file.display().to_string()])
        .output()
        .expect("standalone mo test");
    assert!(
        standalone_test.status.success(),
        "standalone mo test must pass: stdout={} stderr={}",
        String::from_utf8_lossy(&standalone_test.stdout),
        String::from_utf8_lossy(&standalone_test.stderr)
    );

    let upgrade_check = Command::new(mo_bin())
        .args([
            "check",
            &v2_file.display().to_string(),
            "--upgrade-from",
            &v1_file.display().to_string(),
            "--migrate",
            "Migrations.V2.migrate",
        ])
        .output()
        .expect("mo check --upgrade-from --migrate");
    assert!(
        upgrade_check.status.success(),
        "mo check --upgrade-from --migrate failed: stdout={} stderr={}",
        String::from_utf8_lossy(&upgrade_check.stdout),
        String::from_utf8_lossy(&upgrade_check.stderr)
    );

    let upgrade_test = Command::new(mo_bin())
        .args([
            "test",
            &v2_file.display().to_string(),
            "--upgrade-from",
            &v1_file.display().to_string(),
            "--migrate",
            "Migrations.V2.migrate",
        ])
        .output()
        .expect("mo test --upgrade-from --migrate");
    let upgrade_test_out = String::from_utf8_lossy(&upgrade_test.stdout);
    assert!(
        upgrade_test.status.success(),
        "mo test --upgrade-from --migrate failed: stdout={upgrade_test_out} stderr={}",
        String::from_utf8_lossy(&upgrade_test.stderr)
    );
    assert!(
        upgrade_test_out.contains("passed Migrations.V2.test.1"),
        "expected migration module test to run: {upgrade_test_out}"
    );

    let bad_upgrade_test = Command::new(mo_bin())
        .args([
            "test",
            &v2_file.display().to_string(),
            "--upgrade-from",
            &v1_file.display().to_string(),
            "--migrate",
            "Migrations.V2.missing",
        ])
        .output()
        .expect("mo test --upgrade-from --migrate missing");
    assert_eq!(
        bad_upgrade_test.status.code(),
        Some(1),
        "missing migration fn must fail mo test: stdout={} stderr={}",
        String::from_utf8_lossy(&bad_upgrade_test.stdout),
        String::from_utf8_lossy(&bad_upgrade_test.stderr)
    );

    let diff_out = Command::new(mo_bin())
        .args([
            "diff",
            &v1_file.display().to_string(),
            &v2_file.display().to_string(),
            "--migrate",
            "Migrations.V2.migrate",
            "--json",
        ])
        .output()
        .expect("mo diff --migrate separate module");
    let diff_stdout = String::from_utf8_lossy(&diff_out.stdout);
    assert_eq!(
        diff_out.status.code(),
        Some(0),
        "mo diff with separate migration module must exit 0: stdout={diff_stdout} stderr={}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    assert!(diff_stdout.contains("\"verified\":true"), "{diff_stdout}");
    assert!(diff_stdout.contains("\"alarms\":[]"), "{diff_stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_promise_timeout_counts_in_text_summary_and_receipt() {
    let dir = temp_dir("promise-timeout-summary");
    let solo_file = dir.join("solo.mo");
    std::fs::write(
        &solo_file,
        r#"module Solo

fn slow(x: Int) : Int
  promise "always finishes"
    result == x
    allows x: 13, result: 13
    forbids x: 13, result: 14
  end
  if x != 13
    while true
    end
  end
  x
end
"#,
    )
    .expect("write solo.mo");

    let solo = Command::new(mo_bin())
        .args([
            "test",
            "--seconds",
            "1",
            "--receipt",
            &solo_file.display().to_string(),
        ])
        .output()
        .expect("run timed-out solo promise");
    let solo_out = String::from_utf8_lossy(&solo.stdout);
    let solo_err = String::from_utf8_lossy(&solo.stderr);
    assert_eq!(solo.status.code(), Some(1), "out={solo_out} err={solo_err}");
    assert!(solo_err.contains("E1404"), "err={solo_err}");
    assert!(
        solo_out.contains("0 passed, 0 failed, 0 stopped, 1 timed out\n"),
        "expected timed out count in summary: {solo_out}"
    );
    assert!(solo_out.contains("verdict: FAIL\n"), "out={solo_out}");
    assert!(
        solo_out.contains("promises: 0/1"),
        "expected timed out promise in receipt total: {solo_out}"
    );

    let mixed_file = dir.join("mixed.mo");
    std::fs::write(
        &mixed_file,
        r#"module Mixed

fn slow(x: Int) : Int
  promise "always finishes"
    result == x
    allows x: 13, result: 13
    forbids x: 13, result: 14
  end
  if x != 13
    while true
    end
  end
  x
end

test "passing sibling"
  assert slow(13) == 13
end
"#,
    )
    .expect("write mixed.mo");

    let mixed = Command::new(mo_bin())
        .args([
            "test",
            "--seconds",
            "1",
            "--receipt",
            &mixed_file.display().to_string(),
        ])
        .output()
        .expect("run mixed promise + test");
    let mixed_out = String::from_utf8_lossy(&mixed.stdout);
    let mixed_err = String::from_utf8_lossy(&mixed.stderr);
    assert_eq!(
        mixed.status.code(),
        Some(1),
        "out={mixed_out} err={mixed_err}"
    );
    assert!(mixed_err.contains("E1404"), "err={mixed_err}");
    assert!(
        mixed_out.contains("1 passed, 0 failed, 0 stopped, 1 timed out\n"),
        "expected mixed timed out count in summary: {mixed_out}"
    );
    assert!(mixed_out.contains("verdict: FAIL\n"), "out={mixed_out}");
    assert!(mixed_out.contains("promises: 0/1"), "out={mixed_out}");
    assert!(mixed_out.contains("white-box 1/1"), "out={mixed_out}");

    let _ = std::fs::remove_dir_all(&dir);
}
