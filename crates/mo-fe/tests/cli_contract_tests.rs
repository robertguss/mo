#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use mo_def::MO_CORE_TEXT_VERSION;

const ENTRY_PROGRAM: &str = r#"(Program () ((FunDecl "entry" () (int) (lit (int 1)) "Example" (function) 0)) () "entry" (noSource))"#;
const REFUSED_PROGRAM: &str = r#"(Program () ((FunDecl "entry" () (tuple ((int))) (tuple ((lit (int 1)))) "Example" (function) 0)) () "entry" (noSource))"#;
const WORLD: &str = "(World () () () () () () 0 (RandomState 0x0000000000000001 0x0000000000000001 0x0000000000000001 0x0000000000000001) () ())";
const FORMATTED_SOURCE: &str = "module Example\nfn result() : Int\n  1\nend\n";
const INVALID_SOURCE: &str = "module Example\nfn\n";

struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str) -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("mo-fe-{}-{name}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn write(&self, path: &str, bytes: impl AsRef<[u8]>) -> io::Result<()> {
        fs::write(self.0.join(path), bytes)
    }

    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        fs::read(self.0.join(path))
    }

    fn run(&self, args: &[&str], status: i32) -> io::Result<Output> {
        self.invoke(args, status, None)
    }

    fn invoke(&self, args: &[&str], status: i32, input: Option<&str>) -> io::Result<Output> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mo-fe"));
        command.args(args).current_dir(&self.0);
        let output = if let Some(input) = input {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("missing child stdin pipe"))?;
            stdin.write_all(input.as_bytes())?;
            drop(stdin);
            child.wait_with_output()?
        } else {
            command.output()?
        };
        assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
        Ok(output)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn core(payload: &str) -> String {
    format!("(core {MO_CORE_TEXT_VERSION} {payload})\n")
}

#[test]
fn codegen_core_batch_reports_every_input_and_writes_only_successes() -> io::Result<()> {
    let workspace = Workspace::new("codegen-batch")?;
    let bigint = r#"(Program () ((FunDecl "entry" () (bigInt) (lit (bigInt -258)) "Example" (function) 0)) () "entry" (noSource))"#;
    workspace.write("entry.core", core(ENTRY_PROGRAM))?;
    workspace.write("malformed.core", "not Core\n")?;
    workspace.write("refused.core", core(REFUSED_PROGRAM))?;
    workspace.write("-bigint.core", core(bigint))?;
    fs::create_dir(workspace.0.join("out"))?;
    let output = workspace.run(
        &[
            "codegen-core-batch",
            "--kind",
            "program",
            "--out-dir=out",
            "--",
            "entry.core",
            "malformed.core",
            "refused.core",
            "-bigint.core",
        ],
        0,
    )?;
    let first = workspace.read("out/0.bc")?;
    let last = workspace.read("out/3.bc")?;
    assert!(first.starts_with(b"MOBC") && last.starts_with(b"MOBC"));
    for path in ["out/1.bc", "out/2.bc"] {
        assert!(!workspace.0.join(path).try_exists()?, "{path}");
    }
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "0 {}\n4 E1019\n5 E1201 Zero/one-element tuples cannot come from lowering.\n0 {}\n",
            first.len(),
            last.len()
        )
    );
    assert!(output.stderr.is_empty());

    let output = workspace.run(
        &["codegen-core-batch", "--bigints", "--", "-bigint.core"],
        0,
    )?;
    assert_eq!(output.stdout, b"0 2:0201\n");
    assert!(output.stderr.is_empty());
    Ok(())
}

#[test]
fn invalid_frontend_options_fail_cleanly() -> io::Result<()> {
    let workspace = Workspace::new("invalid-options")?;
    workspace.write("entry.core", core(ENTRY_PROGRAM))?;
    workspace.write("example.mo", FORMATTED_SOURCE)?;
    let cases: &[(&[&str], &str)] = &[
        (
            &["check", "--json", "--emit=core", "example.mo"],
            "cannot be combined",
        ),
        (&["check", "--stage", "unknown"], "invalid --stage"),
        (&["check", "--emit", "types"], "unsupported --emit"),
        (&["check", "--lib"], "--lib requires an argument"),
        (&["lower", "--lib"], "--lib requires an argument"),
        (
            &["codegen-core-batch", "--out-dir"],
            "--out-dir requires an argument",
        ),
        (&["core-check", "--kind"], "--kind requires an argument"),
        (&["core-print", "--kind"], "--kind requires an argument"),
        (
            &["core-check-batch", "--kind"],
            "--kind requires an argument",
        ),
        (
            &["core-print-batch", "--kind"],
            "--kind requires an argument",
        ),
        (&["--core-test", "entry.core"], "expected FILE.core TEST"),
        (&["unrecognized"], "unknown subcommand"),
    ];
    for &(args, text) in cases {
        let out = workspace.run(args, 2)?;
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        let diagnostic = String::from_utf8_lossy(&out.stderr);
        assert!(diagnostic.contains(text), "{args:?}: {diagnostic}");
    }
    let help = workspace.run(&["--help"], 0)?;
    for command in [
        "core-check",
        "core-print",
        "parse-batch",
        "lower",
        "codegen-core-batch",
    ] {
        assert!(String::from_utf8_lossy(&help.stdout).contains(&format!("mo-fe {command}")));
    }
    Ok(())
}

#[test]
fn frontend_missing_sources_are_errors() -> io::Result<()> {
    let workspace = Workspace::new("missing-source")?;
    for command in ["check", "lower"] {
        let out = workspace.run(&[command, "missing.mo"], 1)?;
        assert!(out.stdout.is_empty(), "{command}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("missing.mo"));
    }
    for command in ["core-print", "core-check"] {
        let out = workspace.run(&[command, "missing.core"], 2)?;
        assert!(out.stdout.is_empty(), "{command}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("missing.core"));
    }
    Ok(())
}

#[test]
fn parse_batch_check_and_lower_subcommands_cover_all_stages() -> io::Result<()> {
    let workspace = Workspace::new("stages")?;
    let valid_src = "module Demo\nfn add(a: Int, b: Int) : Int\n  a + b\nend\nfn main(console: Console)\n  console.print(\"#{add(2, 3)}\")\nend\ntest \"adds\"\n  assert add(2, 3) == 5\nend\n";
    let type_err_src = "module Bad\nfn wrong() : Int\n  \"text\"\nend\n";
    let frag_src = "x = 1 + 2\n";
    workspace.write("demo.mo", valid_src)?;
    workspace.write("bad.mo", type_err_src)?;
    workspace.write("invalid.mo", INVALID_SOURCE)?;
    workspace.write("frag.mo", frag_src)?;

    let pb = workspace.run(&["parse-batch", "--", "demo.mo", "invalid.mo"], 0)?;
    let pb_s = String::from_utf8_lossy(&pb.stdout);
    assert!(pb_s.contains("E0017"), "{pb_s}");
    let pb_hdr = workspace.run(&["parse-batch", "--header", "--", "demo.mo"], 0)?;
    assert!(!pb_hdr.stdout.is_empty());
    let pb_frag = workspace.run(&["parse-batch", "--fragment", "--", "frag.mo"], 0)?;
    assert!(!pb_frag.stdout.is_empty());

    for stage in ["load", "modules", "signatures", "full"] {
        let out = workspace.run(
            &[
                "check",
                &format!("--stage={stage}"),
                "--no-library",
                "demo.mo",
            ],
            0,
        )?;
        assert!(out.stderr.is_empty(), "{stage}: {:?}", out.stderr);
    }
    let chk_json = workspace.run(&["check", "--no-library", "--json", "demo.mo"], 0)?;
    assert!(String::from_utf8_lossy(&chk_json.stdout).contains("\"record\":\"totals\""));
    let chk_err = workspace.run(&["check", "--no-library", "--json", "bad.mo"], 1)?;
    let chk_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&chk_err.stdout),
        String::from_utf8_lossy(&chk_err.stderr)
    );
    assert!(chk_combined.contains("\"code\":\"E"), "{chk_combined}");

    let emit_core = workspace.run(&["check", "--no-library", "--emit=core", "demo.mo"], 0)?;
    assert!(String::from_utf8_lossy(&emit_core.stdout).starts_with("(core "));
    let emit_core_tests = workspace.run(
        &[
            "check",
            "--no-library",
            "--emit=core",
            "--emit-tests",
            "demo.mo",
        ],
        0,
    )?;
    assert!(String::from_utf8_lossy(&emit_core_tests.stdout).contains("Demo"));
    let emit_bc = workspace.run(&["check", "--no-library", "--emit=bytecode", "demo.mo"], 0)?;
    assert!(String::from_utf8_lossy(&emit_bc.stdout).contains("Demo"));

    let low = workspace.run(&["lower", "--no-library", "demo.mo"], 0)?;
    assert!(String::from_utf8_lossy(&low.stdout).starts_with("(core "));
    let low_tests = workspace.run(&["lower", "--tests", "--no-library", "demo.mo"], 0)?;
    assert!(String::from_utf8_lossy(&low_tests.stdout).starts_with("(core "));
    let low_err = workspace.run(&["lower", "--no-library", "--json", "bad.mo"], 1)?;
    let low_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&low_err.stdout),
        String::from_utf8_lossy(&low_err.stderr)
    );
    assert!(
        low_combined.contains("\"record\":\"diagnostic\""),
        "{low_combined}"
    );
    let lb = workspace.run(
        &["lower-batch", "--no-library", "--", "demo.mo", "bad.mo"],
        0,
    )?;
    assert!(!lb.stdout.is_empty());
    Ok(())
}

#[test]
fn core_check_print_batches_and_core_execution_work_across_vm_and_jit() -> io::Result<()> {
    let workspace = Workspace::new("core-exec")?;
    let program = core(ENTRY_PROGRAM);
    let run_doc = core(&format!("(Run {ENTRY_PROGRAM} {WORLD} (entry ()) 0)"));
    let bad_core = core(REFUSED_PROGRAM);
    workspace.write("prog.core", &program)?;
    workspace.write("run.core", &run_doc)?;
    workspace.write("bad.core", &bad_core)?;
    workspace.write("malformed.core", "not core\n")?;

    let cc_ok = workspace.run(&["core-check", "prog.core"], 0)?;
    assert!(cc_ok.stderr.is_empty());
    let cc_run = workspace.run(&["core-check", "--kind=run", "run.core"], 0)?;
    assert!(cc_run.stderr.is_empty());
    let cc_stdin = workspace.invoke(&["core-check", "--json", "-"], 1, Some("not core\n"))?;
    assert!(String::from_utf8_lossy(&cc_stdin.stderr).contains("\"record\":\"diagnostic\""));

    let cp_ok = workspace.run(&["core-print", "prog.core"], 0)?;
    assert!(String::from_utf8_lossy(&cp_ok.stdout).starts_with("(core "));
    let cp_run = workspace.run(&["core-print", "--kind=run", "run.core"], 0)?;
    assert!(String::from_utf8_lossy(&cp_run.stdout).contains("(Run "));
    let cp_bad = workspace.run(&["core-print", "--json", "malformed.core"], 1)?;
    assert!(String::from_utf8_lossy(&cp_bad.stderr).contains("\"record\":\"diagnostic\""));

    let ccb = workspace.run(
        &[
            "core-check-batch",
            "--kind=auto",
            "prog.core",
            "run.core",
            "malformed.core",
        ],
        0,
    )?;
    assert_eq!(String::from_utf8_lossy(&ccb.stdout).lines().count(), 3);
    let cpb = workspace.run(
        &[
            "core-print-batch",
            "--kind=auto",
            "prog.core",
            "malformed.core",
        ],
        0,
    )?;
    assert!(!cpb.stdout.is_empty());

    let vm_run = workspace.run(&["--engine", "vm", "--core", "run.core"], 0)?;
    let vm_out = String::from_utf8_lossy(&vm_run.stdout);
    assert!(
        vm_out.contains("returned") && vm_out.contains("1"),
        "{vm_out}"
    );

    let vm_test = workspace.run(&["--engine", "vm", "--core-test", "prog.core", "entry"], 0)?;
    assert!(String::from_utf8_lossy(&vm_test.stdout).contains("1"));

    #[cfg(feature = "jit")]
    {
        let jit_run = workspace.run(&["--engine", "jit", "--core", "run.core"], 0)?;
        assert_eq!(jit_run.stdout, vm_run.stdout);
        let jit_test =
            workspace.run(&["--engine", "jit", "--core-test", "prog.core", "entry"], 0)?;
        assert_eq!(jit_test.stdout, vm_test.stdout);
    }

    Ok(())
}
