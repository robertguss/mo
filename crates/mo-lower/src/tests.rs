use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use mo_base::{DiagBag, SourceMap};
use mo_check::{LibraryMode, LoadOptions, check_program, load_program, load_program_sources};
use mo_core::{check_program_services, print_program};
use mo_def::ErrorCode;

use crate::{
    LowerOptions, lower_for_tests, lower_services, lower_test_services, lower_with_options,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("mo-lower-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let p = self.path.join(rel);
        fs::write(&p, contents).expect("write temp source");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn load_test_program(
    sources: &mut SourceMap,
    source: &str,
    with_lib: bool,
    diags: &mut DiagBag,
) -> (Option<mo_check::ModuleSet>, Option<TempDir>) {
    if with_lib {
        let tmp = TempDir::new("lib");
        let path = tmp.write("main.mo", source);
        let options = LoadOptions {
            library: LibraryMode::default_embedded(),
            ..LoadOptions::default()
        };
        let path_str = path.to_string_lossy().into_owned();
        let modules = load_program(sources, &path_str, &options, diags);
        (modules, Some(tmp))
    } else {
        let _ = sources
            .add_bytes(b"main.mo".to_vec(), source.as_bytes().to_vec())
            .expect("add source");
        (load_program_sources(sources, None, diags), None)
    }
}

fn check_and_lower(source: &str, with_lib: bool, tests_mode: bool) -> (Option<String>, DiagBag) {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let (modules, _tmp_guard) = load_test_program(&mut sources, source, with_lib, &mut diags);
    let Some(modules) = modules else {
        return (None, diags);
    };
    let Some(checked) = check_program(Some(&sources), modules, &mut diags) else {
        return (None, diags);
    };
    let lowered = if tests_mode {
        lower_test_services(&checked, Some(&sources), &mut diags)
    } else {
        lower_services(&checked, Some(&sources), &mut diags)
    };
    let Some(lowered) = lowered else {
        return (None, diags);
    };
    let svc = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    let ok = check_program_services(&lowered.arena, &lowered.program, svc, &mut diags);
    assert!(
        ok,
        "lowered Core failed mo_core::check_program_services: {:?}",
        diags.items()
    );
    let printed = print_program(&lowered.arena, &lowered.program).expect("print_program");
    (Some(printed), diags)
}

fn compile_test_image(source: &str, with_lib: bool) -> mo_vm::Image {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let (modules, _tmp_guard) = load_test_program(&mut sources, source, with_lib, &mut diags);
    assert!(modules.is_some(), "load failed: {:?}", diags.items());
    let modules = modules.expect("load");
    let checked = check_program(Some(&sources), modules, &mut diags);
    assert!(checked.is_some(), "check failed: {:?}", diags.items());
    let checked = checked.expect("check");
    let lowered = lower_services(&checked, Some(&sources), &mut diags);
    assert!(lowered.is_some(), "lowering failed: {:?}", diags.items());
    let lowered = lowered.expect("lower");
    let bytes = mo_codegen::compile(&lowered.arena, &lowered.program, &mut diags);
    assert!(!diags.has_any(), "unexpected diags: {:?}", diags.items());
    let bytes = bytes.expect("compile");
    let file = mo_bytecode::load(&bytes).expect("bytecode verifies");
    mo_vm::Image::init(file, mo_vm::Limits::default()).expect("image init")
}

fn returned(image: &mo_vm::Image, outcome: mo_vm::Outcome) -> mo_heap::Value {
    match outcome {
        mo_vm::Outcome::Returned(value) => Ok(value),
        mo_vm::Outcome::Failed(defect) | mo_vm::Outcome::Stopped(defect) => {
            Err(mo_vm::render_defect(image.file(), &defect))
        }
    }
    .expect("VM returned a value")
}

fn check_lower_compile_and_run_with_lib(source: &str, with_lib: bool) -> i64 {
    let image = compile_test_image(source, with_lib);
    let entry = image.find_main_entry().expect("main entry");
    let mut process = mo_vm::Process::new(
        &image,
        mo_vm::Limits::default(),
        mo_host::HostContext::stdio(Vec::new(), Vec::new()),
    );
    returned(&image, process.call(entry, Vec::new())).as_int()
}

fn check_lower_compile_and_run(source: &str) -> i64 {
    check_lower_compile_and_run_with_lib(source, false)
}

#[test]
fn lowers_generics_patterns_loops_and_derived_abilities() {
    let src = r#"module Main

struct Pair(A, B)
  first: A
  second: B
end

enum Shape
  Circle(Int)
  Rect(width: Int, height: Int)
end

fn swap(p: Pair(A, B)) : Pair(B, A)
  Pair(first: p.second, second: p.first)
end

fn describe(s: Shape) : Text
  case s
    Circle(r): "c=#{r}"
    Rect(width: w, height: h) if w == h: "sq=#{w}"
    Rect(width: w, height: h): "rect=#{w}x#{h}"
  end
end

fn sum_range(n: Int) : Int
  var total = 0
  for i in 0..n
    total += i
  end
  total
end

fn main() : Int
  p = swap(Pair(first: 1, second: "hi"))
  t = p.to_text
  _ = describe(Circle(3))
  _ = describe(Rect(width: 2, height: 2))
  _ = (Pair(first: 1, second: 2) < Pair(first: 1, second: 3))
  if t.empty?
    1
  else
    sum_range(5)
  end
end
"#;
    let (core, diags) = check_and_lower(src, false, false);
    assert!(!diags.has_any(), "unexpected diags: {:?}", diags.items());
    let core = core.expect("core text");
    assert!(core.contains("Main.main"));
    assert!(core.contains("%entry"));
    assert!(core.contains("Main::Main.swap("));
    assert!(core.contains(".%to_text("));
    assert!(core.contains(".%compare("));
}

#[test]
fn lowers_scalars_float_negative_min_and_triple_text() {
    let src = r#"module Main

fn take_float(x: Float) : Float
  x
end

fn take_decimal(x: Decimal) : Decimal
  x
end

fn take_byte(x: Byte) : Byte
  x
end

fn take_big(x: BigInt) : BigInt
  x
end

fn main() : Int
  min_i = -9223372036854775808
  _ = min_i
  f1 = take_float(-0.0)
  f2 = take_float(0b1010)
  f3 = take_float(0x10)
  _ = (f1, f2, f3)
  d = take_decimal(-12.345)
  b = take_byte(255)
  big = take_big(-0x1_0000_0000_0000_0000)
  ch = '\u{1f600}'
  s = """
    hello #{42}
      world
    """
  _ = (d, b, big, ch, s)
  0
end
"#;
    let (core, diags) = check_and_lower(src, false, false);
    assert!(!diags.has_any(), "unexpected diags: {:?}", diags.items());
    let core = core.expect("core text");
    assert!(core.contains("-9223372036854775808"));
    assert!(core.contains("-12345000000000000000"));
}

#[test]
fn lowers_specs_promises_anchors_and_vacuity() {
    let src = r#"module Main

fn double(x: Int) : Int
  examples
    double(2) == 4
  end
  promise "non-negative stays non-negative"
    x >= 0 implies result >= 0
    allows x: 3, result: 6
    forbids x: 3, result: -1
  end
  x * 2
end

test "double works"
  assert double(5) == 10
end
"#;
    let (core, diags) = check_and_lower(src, false, true);
    assert!(!diags.has_any(), "unexpected diags: {:?}", diags.items());
    let core = core.expect("core text");
    assert!(core.contains("Main.double.example.1"));
    assert!(core.contains("Main.double.promise.1"));
    assert!(core.contains("Main.double.promise.1.allows.1"));
    assert!(core.contains("Main.double.promise.1.forbids.1"));
    assert!(core.contains("Main.test.1"));

    let mut sources = SourceMap::new();
    let mut diags2 = DiagBag::new();
    let _ = sources
        .add_bytes(b"main.mo".to_vec(), src.as_bytes().to_vec())
        .expect("add");
    let mods = load_program_sources(&mut sources, None, &mut diags2).expect("load");
    let checked = check_program(Some(&sources), mods, &mut diags2).expect("check");
    let lowered = lower_for_tests(&checked, Some(&sources), &mut diags2).expect("lower");
    assert_eq!(lowered.promises.len(), 1);
    assert_eq!(lowered.promises[0].name, "Main.double.promise.1");
    assert_eq!(lowered.promises[0].parameters.len(), 1);
    assert_eq!(lowered.promises[0].parameters[0].name, "Int");
}

#[test]
fn lowers_json_ability_and_schema() {
    let src = r#"module Main

use Json

struct Item
  name: Text
  count: Int
  note: Option(Text)
end

fn main() : Int
  item = Item(name: "apple", count: 3, note: None)
  j = item.to_json
  decoded = Json.from_json[Item](j)
  _ = Json.schema[Item]()
  if decoded == Ok(item): 0 else: 1
end
"#;
    let (core, diags) = check_and_lower(src, true, false);
    assert!(!diags.has_any(), "unexpected diags: {:?}", diags.items());
    let core = core.expect("core text");
    assert!(core.contains(".%to_json("));
    assert!(core.contains(".%from_json("));
    assert!(core.contains(".%json_schema("));

    let pid_generic_src = r#"module Main
enum Cmd(T)
  Send(T)
end
struct Holder
  target: Option(Pid(Cmd(Text)))
end
fn main() : Int
  h = Holder(target: None)
  if h.target is None: 0 else: 1
end
"#;
    let (core2, diags2) = check_and_lower(pid_generic_src, true, false);
    assert!(!diags2.has_any(), "unexpected diags: {:?}", diags2.items());
    let core2 = core2.expect("core text");
    assert!(
        core2.contains(r#"(DataDecl "Main.Cmd(Text)" ((Ctor "Send""#),
        "expected lowered Cmd(Text) constructors in Core: {core2}"
    );
}

#[test]
fn rejects_e1150_cyclic_deferred_constant_global() {
    let src = "module Main\n\nfn call_a() : Int\n  a()\nend\n\nfn read_b() : Int\n  b\nend\n\na = fn() read_b() end\nb = call_a()\n\nfn main() : Int\n  a() + b\nend\n";
    let (core, diags) = check_and_lower(src, false, false);
    assert!(core.is_none());
    assert_eq!(diags.items().len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::LowerUnfinished);
    assert_eq!(
        diags.items()[0].message.as_str_lossy(),
        "this constant's deferred function needs globals not yet initialized"
    );
}

#[test]
fn runs_acyclic_deferred_constant_reads() {
    let direct = "module Main\n\nhandler = fn() base end\n\nbase = 13\n\nfn main() : Int\n  handler() + base\nend\n";
    assert_eq!(check_lower_compile_and_run(direct), 26);

    let through_helper = "module Main\n\nf = fn() helper() end\n\nfn helper() : Int\n  base\nend\n\nbase = 13\n\nfn main() : Int\n  f()\nend\n";
    assert_eq!(check_lower_compile_and_run(through_helper), 13);

    let higher_order = "module Main\n\nhandler = fn() runner(fn() base end) end\n\nfn runner(action: fn() : Int) : Int\n  action()\nend\n\nbase = 13\n\nfn main() : Int\n  handler()\nend\n";
    assert_eq!(check_lower_compile_and_run(higher_order), 13);
}

#[test]
fn rejects_e1151_arena_budget_exhausted() {
    let src = "module Main\n\nfn main() : Int\n  42\nend\n";
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let _ = sources
        .add_bytes(b"main.mo".to_vec(), src.as_bytes().to_vec())
        .expect("add");
    let mods = load_program_sources(&mut sources, None, &mut diags).expect("load");
    let checked = check_program(Some(&sources), mods, &mut diags).expect("check");
    let opts = LowerOptions {
        arena_limit: 128,
        ..LowerOptions::default()
    };
    let lowered = lower_with_options(&checked, Some(&sources), &opts, &mut diags);
    assert!(lowered.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::LowerNoMemory);
    assert_eq!(
        diags.items()[0].message.as_str_lossy(),
        "the lowering arena has no room"
    );
}

#[test]
fn rejects_e1152_work_limit_exhausted() {
    let src = "module Main\n\nfn main() : Int\n  42\nend\n";
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let _ = sources
        .add_bytes(b"main.mo".to_vec(), src.as_bytes().to_vec())
        .expect("add");
    let mods = load_program_sources(&mut sources, None, &mut diags).expect("load");
    let checked = check_program(Some(&sources), mods, &mut diags).expect("check");
    let opts = LowerOptions {
        work_limit: 5,
        ..LowerOptions::default()
    };
    let lowered = lower_with_options(&checked, Some(&sources), &opts, &mut diags);
    assert!(lowered.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::LowerWork);
    assert_eq!(
        diags.items()[0].message.as_str_lossy(),
        "lowering exceeds its work limit"
    );
}

#[test]
fn rejects_e1153_deep_generic_instantiation() {
    let mut src = String::from("module Main\n\nfn g0(x: T) : T\n  x\nend\n\n");
    for i in 1..=70u32 {
        src.push_str(&format!("fn g{i}(x: T) : T\n  g{}(x)\nend\n\n", i - 1));
    }
    src.push_str("fn main() : Int\n  g70(0)\nend\n");
    let (core, diags) = check_and_lower(&src, false, false);
    assert!(core.is_none());
    assert_eq!(diags.items().len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::LowerDepth);
    assert_eq!(
        diags.items()[0].message.as_str_lossy(),
        "generic instantiation is nested too deeply"
    );
}

#[test]
fn deterministic_fuzz_smoke_never_panics() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let next = |s: &mut u64| -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    };
    for case in 0..48 {
        let mut src = String::from("module Main\n\nfn main() : Int\n  var acc = 0\n");
        let n_stmts = (next(&mut state) % 12) + 1;
        for s in 0..n_stmts {
            let pick = next(&mut state) % 6;
            match pick {
                0 => src.push_str(&format!("  acc += {}\n", next(&mut state) % 7)),
                1 => src.push_str(&format!(
                    "  if acc > {}\n    acc -= 1\n  else\n    acc += 2\n  end\n",
                    s
                )),
                2 => src.push_str("  for i in 0..3\n    acc += i\n  end\n"),
                3 => src.push_str(&format!(
                    "  x_{s} = [1, 2, 3]\n  for v in x_{s}\n    acc += v\n  end\n"
                )),
                4 => src.push_str(&format!(
                    "  c_{s} = case acc\n    0: 1\n    1 | 2: 3\n    _: 4\n  end\n  acc += c_{s}\n"
                )),
                _ => src.push_str(&format!("  f_{s} = fn(k) k + 1 end\n  acc = f_{s}(acc)\n")),
            }
        }
        src.push_str("  acc % 100\nend\n");
        let (core, diags) = check_and_lower(&src, false, false);
        assert!(
            core.is_some() && !diags.has_any(),
            "fuzz case {case} failed: {:?}\n{src}",
            diags.items()
        );
    }
}

#[test]
fn lowers_slice_1_4_generics_else_user_ability_and_result_status_main() {
    let src = "\
module Main

ability Measure
  fn points(self: Self, bonus: Int) : Int
end

struct Leaf
  n: Int
end

struct Box(Val)
  val: Val
end

fn points(leaf: Leaf, bonus: Int) : Int
  leaf.n + bonus
end

fn points[Val](b: Box(Val), bonus: Int) : Int where Val: Measure
  b.val.points(bonus) * 2
end

fn score[Item](item: Item, extra: Int) : Int where Item: Measure
  item.points(extra) + Measure.points(item, 1)
end

fn pick_order(b: B, a: A) : (A, B)
  (a, b)
end

fn main() : Result(Int, Text)
  pair = pick_order[Text, Int](\"ok\", 4)
  adj = case pair.0
    0: 99
    else: pair.0
  end
  total = score(Box(val: Leaf(n: 5)), 2) + adj
  Ok(total)
end
";
    let (core, diags) = check_and_lower(src, false, false);
    assert!(core.is_some() && !diags.has_any(), "{:?}", diags.items());
    let exit_code = check_lower_compile_and_run(src);
    assert_eq!(exit_code, 30);
}

#[test]
fn lowers_json_wire_names_omit_none_and_bytes() {
    let src = r#"module Main

use Json

struct Patch
  kind: Text as "type"
  bio: Option(Text)
  data: Bytes as "raw"
end

enum Msg
  Ping as "PING"
  Data(item_id: Text as "itemID", note: Option(Text)) as "data_msg"
end

fn main() : Int
  b = Bytes.from_hex("0102ff") or stop "hex"
  p = Patch(kind: "add", bio: None, data: b)
  encoded = Json.encode(p)
  if encoded != "{\"type\":\"add\",\"raw\":\"AQL_\"}"
    return 1
  end
  if Json.decode_strict[Patch](encoded) != Ok(p)
    return 2
  end
  if Json.encode(Ping) != "\"PING\""
    return 3
  end
  m = Data(item_id: "x", note: None)
  if Json.encode(m) != "{\"data_msg\":{\"itemID\":\"x\"}}"
    return 4
  end
  if Json.decode_strict[Msg](Json.encode(m)) != Ok(m)
    return 5
  end
  0
end
"#;
    let (core, diags) = check_and_lower(src, true, false);
    assert!(core.is_some() && !diags.has_any(), "{:?}", diags.items());
    assert_eq!(check_lower_compile_and_run_with_lib(src, true), 0);
}

#[test]
fn lowers_scientific_floats_and_byte_literals_in_exprs_and_patterns() {
    let src = r#"module Main

fn classify(b: Byte) : Int
  case b
    b'a': 10
    b'\n': 20
    b'\r': 30
    b'\t': 40
    b'\\': 50
    b'\'': 60
    b'\0': 70
    b'\xFF': 80
    _: 0
  end
end

fn main() : Int
  f1 = 1e-6
  f2 = 6.022e23
  f3 = 1_000.5E+3
  f4 = -1e-6
  return 1 if f1 + f4 != 0.0
  return 2 if f3 != 1000500.0
  return 3 if not (f2 > 6.0e23)
  sum = classify(97) + classify(10) + classify(13) + classify(9) + classify(b'\\') + classify(b'\'') + classify(0) + classify(255)
  return 4 if sum != 360
  0
end
"#;
    let (core, diags) = check_and_lower(src, false, false);
    assert!(core.is_some() && !diags.has_any(), "{:?}", diags.items());
    assert_eq!(check_lower_compile_and_run(src), 0);
}

fn check_lower_compile_and_run_stop(source: &str) -> Result<i64, String> {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let (modules, _tmp_guard) = load_test_program(&mut sources, source, false, &mut diags);
    let modules = modules.expect("load");
    let checked = check_program(Some(&sources), modules, &mut diags).expect("check");
    let lowered = lower_services(&checked, Some(&sources), &mut diags).expect("lower");
    let bytes = mo_codegen::compile(&lowered.arena, &lowered.program, &mut diags).expect("compile");
    assert!(!diags.has_any(), "unexpected diags: {:?}", diags.items());
    let file = mo_bytecode::load(&bytes).expect("bytecode verifies");
    let image = mo_vm::Image::init(file, mo_vm::Limits::default()).expect("image init");
    let entry = image.find_main_entry().expect("main entry");
    let mut process = mo_vm::Process::new(
        &image,
        mo_vm::Limits::default(),
        mo_host::HostContext::stdio(Vec::new(), Vec::new()),
    );
    match process.call(entry, Vec::new()) {
        mo_vm::Outcome::Returned(value) => Ok(value.as_int()),
        mo_vm::Outcome::Failed(defect) | mo_vm::Outcome::Stopped(defect) => {
            Err(mo_vm::render_defect(image.file(), &defect))
        }
    }
}

#[test]
fn lowers_dynamic_stop_and_literal_stop() {
    let src_interp = r#"module Main

fn main() : Int
  x = 42
  if false
    stop "fixed"
  end
  stop "id=#{x}"
end
"#;
    let (core, diags) = check_and_lower(src_interp, false, false);
    assert!(!diags.has_any(), "{:?}", diags.items());
    let core_text = core.expect("core text");
    assert!(core_text.contains("(stop \"fixed\")"), "{core_text}");
    assert!(core_text.contains("(stopExpr "), "{core_text}");
    let err = check_lower_compile_and_run_stop(src_interp).unwrap_err();
    assert!(err.contains("detail: id=42"), "{err}");

    let src_opt = r#"module Main

fn main() : Int
  var opt: Option(Int) = None
  msg = "opt missing #{7}"
  v = opt or stop msg
  v
end
"#;
    let err = check_lower_compile_and_run_stop(src_opt).unwrap_err();
    assert!(err.contains("detail: opt missing 7"), "{err}");

    let src_res = r#"module Main

fn main() : Int
  var res: Result(Int, Text) = Error("bad")
  tag = "failed"
  v = res or stop "res #{tag}"
  v
end
"#;
    let err = check_lower_compile_and_run_stop(src_res).unwrap_err();
    assert!(err.contains("detail: res failed"), "{err}");

    let src_guarded = r#"module Main

fn check(bad: Bool, msg: Text) : Int
  if bad
    stop msg
  else
    0
  end
end

fn main() : Int
  if check(false, "ignored") != 0
    return 1
  end
  check(true, "guarded")
end
"#;
    let err = check_lower_compile_and_run_stop(src_guarded).unwrap_err();
    assert!(err.contains("detail: guarded"), "{err}");
}

#[test]
fn runs_constant_dispatch_table_above_referenced_constant_and_customizer() {
    let src = r##"module Main

use Json

handlers = [("ping", handle_ping)]

fn handle_ping(name: Text) : Text
  "#{name}#{footer}"
end

footer = "---"

struct Tagged
  label: Text
end

fn to_json(t: Tagged) : Json
  Json.String("#{t.label}#{footer}")
end

fn to_text(t: Tagged) : Text
  "#{t.label}#{footer}"
end

fn format_tag(t: Tagged) : Text
  t.to_text
end

fn encode_tag(t: Tagged) : Text
  Json.encode(t)
end

formatter = format_tag
encoder = encode_tag

fn main() : Int
  ping = handlers.first.map(fn(p) p.1("ok") end) or ""
  return 1 if ping != "ok---"
  t = Tagged(label: "tag")
  return 2 if formatter(t) != "tag---"
  return 3 if encoder(t) != "\"tag---\""
  0
end
"##;
    let (core, diags) = check_and_lower(src, true, false);
    assert!(core.is_some() && !diags.has_any(), "{:?}", diags.items());
    assert_eq!(check_lower_compile_and_run_with_lib(src, true), 0);
}

#[test]
fn collection_cursors_iterate_without_heap_space() {
    let image = compile_test_image(
        r#"module Main

struct Row
  n: Int
  label: Text
end

enum Item
  Blank
  Number(n: Int, label: Text)
end

fn integers() : Map(Int, Int)
  var many: Map(Int, Int) = {}
  for n in 0..10001
    many = many.set(n, n)
  end
  many.remove(1)
end

many = integers()
members = (0..10001).to_list.to_set.remove(1)
texts = {"ab": "c", "x": "yz"}
decimals = {0: 1.25, 1: 2.75}
ranges = {0: 1..3}
rows = {0: Row(n: 6, label: "row")}
choices = {0: Number(n: 7, label: "item")}
text_members = ["abc"].to_set
decimal_members = [1.25, 2.75].to_set
row_members = [Row(n: 8, label: "set")].to_set

fn main() : Int
  var sum = 0
  for (key, value) in many
    sum += key + value
  end
  for n in members
    sum += n
  end
  for (key, value) in texts
    sum += key.byte_count + value.byte_count
  end
  for (_, d) in decimals
    if d > 1.0
      sum += 1
    end
  end
  for (_, r) in ranges
    for _ in r
      sum += 1
    end
  end
  for (_, row) in rows
    sum += row.n
  end
  for (_, choice) in choices
    case choice
      Blank: sum += 100
      Number(n: n, label: _): sum += n
    end
  end
  for t in text_members
    sum += t.byte_count
  end
  for d in decimal_members
    if d > 1.0
      sum += 1
    end
  end
  for row in row_members
    sum += row.n
  end
  for _ in members
    sum += 1
  end
  return 0 if sum == 150025033
  1
end
"#,
        false,
    );
    let limits = mo_vm::Limits {
        heap_size: 0,
        ..mo_vm::Limits::default()
    };
    let mut process = mo_vm::Process::new(
        &image,
        limits,
        mo_host::HostContext::stdio(Vec::new(), Vec::new()),
    );
    let entry = image.find_main_entry().expect("main entry");
    assert_eq!(
        returned(&image, process.call(entry, Vec::new())).as_int(),
        0
    );
    assert_eq!(process.memory_peak(), 0);
}

#[test]
fn collection_cursors_keep_the_original_snapshot_after_mutation() {
    let source = r#"module Main

fn main() : Int
  var map = {1: 2, 3: 4, 5: 6}.remove(3)
  var set = [1, 3, 5].to_set.remove(3)
  var order = 0
  for pair in map
    map = map.remove(5).set(9, 9)
    order = order * 10 + pair.0 + pair.1
  end
  for item in set
    set = set.remove(5).add(9)
    order = order * 10 + item
  end
  return 0 if map.keys != [1, 9] or set.to_list != [1, 9]
  return 1 if order == 4115
  0
end
"#;
    assert_eq!(check_lower_compile_and_run(source), 1);
}

#[test]
fn bytes_builder_grows_one_buffer() {
    let image = compile_test_image(
        r#"module Main

use BytesBuilder

fn grow(seed: Bytes, count: Int) : Bytes
  var builder = BytesBuilder.from_bytes(seed)
  for _ in 0..count
    builder = builder.push_byte(b'a')
  end
  return builder.build if builder.size == count and not builder.empty?
  stop "invalid builder size"
end

fn main() : Int
  grow(Bytes.empty, 1).size
end
"#,
        true,
    );
    let file = image.file();
    let find = |name: &str| {
        (0..file.functions.len() as u32)
            .find(|&index| file.function_name(index) == name)
            .expect("compiled function")
    };
    for name in ["BytesBuilder.size", "BytesBuilder.empty?"] {
        assert_eq!(
            file.functions[find(name) as usize].parameters[0].ownership,
            mo_bytecode::ParamOwnership::Borrowed
        );
    }
    assert_eq!(
        file.functions[find("BytesBuilder.push_byte") as usize].parameters[0].ownership,
        mo_bytecode::ParamOwnership::Owned
    );
    let count = 100_000;
    let mut process = mo_vm::Process::new(
        &image,
        mo_vm::Limits::default(),
        mo_host::HostContext::stdio(Vec::new(), Vec::new()),
    );
    let seed = process.heap().alloc_bytes(Vec::new()).expect("seed");
    let id = seed.as_heap_ref().node_id();
    let overhead = process.memory_used();
    let value = returned(
        &image,
        process.call(find("Main.grow"), vec![seed, mo_heap::Value::Int(count)]),
    );
    assert_eq!(value.as_heap_ref().node_id(), id);
    assert_eq!(value.as_bytes(), vec![b'a'; count as usize]);
    assert_eq!(process.memory_peak(), overhead + count as usize);
}

#[test]
fn ws_message_unnamed_cases_follow_reference_json_format() {
    let source = r##"module Main
use HttpServer
use Json

fn main() : Int
  msg = HttpServer.WsText("hello")
  enc = Json.encode(msg)
  dec = Json.decode[HttpServer.WsMessage](enc)
  sch = Json.schema[HttpServer.WsMessage]().to_text
  return 1 if enc == "{\"ws_text\":\"hello\"}" and dec == Ok(msg) and not sch.contains?("\"value\"")
  0
end
"##;
    assert_eq!(check_lower_compile_and_run_with_lib(source, true), 1);
}
