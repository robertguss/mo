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
