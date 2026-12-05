#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use mo_def::MO_CORE_TEXT_VERSION;

const ENTRY_PROGRAM: &str = r#"(Program () ((FunDecl "entry" () (int) (lit (int 1)) "Example" (function) 0)) () "entry" (noSource))"#;
const REFUSED_PROGRAM: &str = r#"(Program () ((FunDecl "entry" () (tuple ((int))) (tuple ((lit (int 1)))) "Example" (function) 0)) () "entry" (noSource))"#;
const WORLD: &str = "(World () () () () () () 0 (RandomState 0x0000000000000001 0x0000000000000001 0x0000000000000001 0x0000000000000001) () ())";
const DIRTY_SOURCE: &str = "module Example\nfn result( ) : Int\n 1\nend\n";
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
fn codegen_core_and_roundtrip_agree_on_files_stdin_and_disassembly() -> io::Result<()> {
    let workspace = Workspace::new("bytecode")?;
    let program = core(ENTRY_PROGRAM);
    let run = core(&format!("(Run {ENTRY_PROGRAM} {WORLD} (entry ()) 0)"));
    workspace.write("entry.core", &program)?;

    let output = workspace.run(&["codegen-core", "entry.core", "-o", "-entry.bc"], 0)?;
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    let bytecode = workspace.read("-entry.bc")?;
    assert!(bytecode.starts_with(b"MOBC"));

    let output = workspace.invoke(
        &["codegen-core", "--kind=run", "-", "--output", "-"],
        0,
        Some(&run),
    )?;
    assert_eq!(output.stdout, bytecode);
    assert!(output.stderr.is_empty());
    workspace.write("run.bc", &output.stdout)?;

    let disassembly = workspace.run(&["codegen-core", "--disassemble", "entry.core"], 0)?;
    let listing = String::from_utf8_lossy(&disassembly.stdout);
    assert!(listing.contains("\"Example.entry\""), "{listing}");
    assert!(listing.contains("ret r0"), "{listing}");
    assert!(disassembly.stderr.is_empty());

    let output = workspace.run(&["roundtrip-bc", "--", "-entry.bc"], 0)?;
    assert_eq!(output.stdout, disassembly.stdout);
    assert!(output.stderr.is_empty());
    let output = workspace.run(&["roundtrip-bc", "--check", "--", "-entry.bc", "run.bc"], 0)?;
    assert!(output.stdout.is_empty() && output.stderr.is_empty());

    workspace.write("truncated.bc", &bytecode[..4])?;
    let output = workspace.run(&["roundtrip-bc", "--check", "run.bc", "truncated.bc"], 1)?;
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("truncated.bc: bytecode load failed:"),
        "{diagnostic}"
    );
    Ok(())
}

#[test]
fn codegen_core_failures_preserve_existing_output() -> io::Result<()> {
    let workspace = Workspace::new("codegen-errors")?;
    workspace.write("out.bc", b"previous output")?;
    workspace.write("refused.core", core(REFUSED_PROGRAM))?;
    let output = workspace.run(&["codegen-core", "refused.core", "-o", "out.bc"], 1)?;
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains("error E1201:"), "{diagnostic}");
    assert!(
        diagnostic.contains("Zero/one-element tuples"),
        "{diagnostic}"
    );
    assert_eq!(workspace.read("out.bc")?, b"previous output");

    let output = workspace.invoke(&["codegen-core", "-o", "out.bc"], 1, Some("not Core\n"))?;
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains("error E1019:"), "{diagnostic}");
    assert!(diagnostic.contains("<stdin>:1:"), "{diagnostic}");
    assert_eq!(workspace.read("out.bc")?, b"previous output");
    Ok(())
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
fn format_checks_without_writing_and_reports_invalid_input_as_json() -> io::Result<()> {
    let workspace = Workspace::new("format")?;
    workspace.write("dirty.mo", DIRTY_SOURCE)?;
    workspace.write("invalid.mo", INVALID_SOURCE)?;

    let output = workspace.run(&["format", "--check", "--json", "dirty.mo"], 1)?;
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(workspace.read("dirty.mo")?, DIRTY_SOURCE.as_bytes());

    let output = workspace.invoke(&["format", "--stdin"], 0, Some(DIRTY_SOURCE))?;
    assert_eq!(output.stdout, FORMATTED_SOURCE.as_bytes());
    assert!(output.stderr.is_empty());
    let output = workspace.run(&["format", "dirty.mo"], 0)?;
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(workspace.read("dirty.mo")?, FORMATTED_SOURCE.as_bytes());
    let output = workspace.run(&["format", "--check", "--json", "dirty.mo"], 0)?;
    assert!(output.stdout.is_empty() && output.stderr.is_empty());

    let output = workspace.run(&["format", "--json", "invalid.mo"], 1)?;
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert_eq!(diagnostic.lines().count(), 1, "{diagnostic}");
    assert!(
        diagnostic.starts_with(r#"{"record":"diagnostic","code":"E0017","#),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains(r#""file":"invalid.mo""#),
        "{diagnostic}"
    );
    assert_eq!(workspace.read("invalid.mo")?, INVALID_SOURCE.as_bytes());
    Ok(())
}

#[test]
fn format_batch_frames_successes_and_failures_in_input_order() -> io::Result<()> {
    let workspace = Workspace::new("format-batch")?;
    workspace.write("-dirty.mo", DIRTY_SOURCE)?;
    workspace.write("invalid.mo", INVALID_SOURCE)?;
    workspace.write("formatted.mo", FORMATTED_SOURCE)?;
    let output = workspace.run(
        &[
            "format-batch",
            "--",
            "-dirty.mo",
            "invalid.mo",
            "formatted.mo",
        ],
        0,
    )?;
    let formatted_record = format!("R {}\n{FORMATTED_SOURCE}", FORMATTED_SOURCE.len());
    assert_eq!(
        output.stdout,
        format!("{formatted_record}E 17\n{formatted_record}").as_bytes()
    );
    assert!(output.stderr.is_empty());
    assert_eq!(workspace.read("-dirty.mo")?, DIRTY_SOURCE.as_bytes());
    Ok(())
}

#[test]
fn invalid_frontend_options_fail_before_creating_or_replacing_output() -> io::Result<()> {
    let workspace = Workspace::new("invalid-options")?;
    workspace.write("entry.core", core(ENTRY_PROGRAM))?;
    workspace.write("example.mo", FORMATTED_SOURCE)?;
    workspace.write("existing.bc", b"previous output")?;
    let cases: &[(&[&str], &str)] = &[
        (&["parse", "--fragment", "--header"], "mutually exclusive"),
        (&["parse", "--header", "--fragment"], "mutually exclusive"),
        (&["format", "--stdout", "--check"], "mutually exclusive"),
        (&["format", "--check", "--stdout"], "mutually exclusive"),
        (
            &["check", "--json", "--emit=core", "example.mo"],
            "cannot be combined",
        ),
        (&["check", "--stage", "unknown"], "invalid --stage"),
        (&["check-batch", "--stage=unknown"], "invalid --stage"),
        (&["check", "--emit", "types"], "unsupported --emit"),
        (&["check", "--lib"], "--lib requires an argument"),
        (&["lower", "--lib"], "--lib requires an argument"),
        (&["emit", "--lib"], "--lib requires an argument"),
        (&["emit", "example.mo"], "requires -o OUT.bc"),
        (&["emit", "example.mo", "-o"], "requires an output path"),
        (
            &[
                "codegen-core",
                "--kind",
                "unknown",
                "entry.core",
                "-o",
                "existing.bc",
            ],
            "expected auto, program, or run",
        ),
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
    assert_eq!(workspace.read("example.mo")?, FORMATTED_SOURCE.as_bytes());
    assert_eq!(workspace.read("existing.bc")?, b"previous output");
    let help = workspace.run(&["--help"], 0)?;
    for command in [
        "parse",
        "lower",
        "codegen-core-batch",
        "roundtrip-bc",
        "emit",
    ] {
        assert!(String::from_utf8_lossy(&help.stdout).contains(&format!("mo-fe {command}")));
    }
    Ok(())
}

#[test]
fn frontend_missing_sources_are_errors_and_emit_preserves_the_target() -> io::Result<()> {
    let workspace = Workspace::new("missing-source")?;
    workspace.write("existing.bc", b"previous output")?;
    for command in ["parse", "format", "check", "lower"] {
        let out = workspace.run(&[command, "missing.mo"], 1)?;
        assert!(out.stdout.is_empty(), "{command}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("missing.mo"));
    }
    let out = workspace.run(&["emit", "missing.mo", "-o", "existing.bc"], 1)?;
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing.mo"));
    assert_eq!(workspace.read("existing.bc")?, b"previous output");
    for command in ["core-print", "core-check", "codegen-core"] {
        let out = workspace.run(&[command, "missing.core"], 2)?;
        assert!(out.stdout.is_empty(), "{command}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("missing.core"));
    }
    Ok(())
}
