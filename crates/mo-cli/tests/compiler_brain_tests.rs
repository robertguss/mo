#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-brain-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(fs::canonicalize(dir)?)
}

fn mo(command: &str) -> Result<Child, Box<dyn Error>> {
    Ok(Command::new(env!("CARGO_BIN_EXE_mo"))
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?)
}

fn json_text(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

const PROGRAM: &str = r#"module Main

fn double(n: Int) : Int
  examples
    double(2) == 4
    double(3) == 7
  end

  n * 2
end

fn main(console: Console) : Unit
  total = double(21)
  console.print("😀 #{total}")
end
"#;

#[test]
fn mcp_serves_compiler_tools_to_an_agent() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("mcp")?;
    let file = dir.join("main.mo");
    fs::write(&file, PROGRAM)?;
    let path = json_text(&file.to_string_lossy());

    let mut child = mo("mcp")?;
    let call = |id: u32, tool: &str, arguments: String| {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"{tool}\",\"arguments\":{arguments}}}}}\n"
        )
    };
    let mut input = String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
    input.push_str(&call(2, "mo_test", format!("{{\"file\":{path}}}")));
    input.push_str(&call(
        3,
        "mo_type_at",
        format!("{{\"file\":{path},\"line\":14,\"column\":22}}"),
    ));
    input.push_str(&call(
        4,
        "mo_references",
        format!("{{\"file\":{path},\"line\":3,\"column\":5}}"),
    ));
    input.push_str(&call(
        5,
        "mo_check",
        "{\"file\":\"/no/such/main.mo\"}".into(),
    ));
    input.push_str(&call(6, "mo_symbols", format!("{{\"file\":{path}}}")));
    input.push_str(&call(
        7,
        "mo_symbols",
        "{\"file\":\"/no/such/main.mo\"}".into(),
    ));
    child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(input.as_bytes())?;
    let output = child.wait_with_output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let replies: Vec<&str> = stdout.lines().collect();
    assert_eq!(replies.len(), 7, "{stdout}");

    for tool in [
        "mo_check",
        "mo_test",
        "mo_fix",
        "mo_symbols",
        "mo_diff",
        "mo_replay",
        "mo_type_at",
        "mo_references",
    ] {
        assert!(
            replies[0].contains(&format!("\"name\":\"{tool}\"")),
            "{tool}"
        );
    }
    assert!(
        replies[1].contains("Main.double.example.2")
            && replies[1].contains("\\\"outcome\\\":\\\"failed\\\""),
        "the failing example is reported: {}",
        replies[1]
    );
    assert!(
        replies[2].contains("\\\"type\\\":\\\"Int\\\"")
            && replies[2].contains("\\\"definition\\\":{")
            && replies[2].contains("\\\"line\\\":13,\\\"column\\\":3,"),
        "total is an Int bound on line 13: {}",
        replies[2]
    );
    let uses = replies[3].matches("\\\"line\\\":").count();
    assert_eq!(
        uses, 4,
        "double: its declaration, one call and two examples: {}",
        replies[3]
    );
    assert!(
        replies[4].contains("\\\"record\\\":\\\"diagnostic\\\"")
            && replies[4].contains("\"isError\":false"),
        "a check that finds errors is still a successful tool call: {}",
        replies[4]
    );
    assert!(
        replies[5].contains("\\\"schema_version\\\":1")
            && !replies[5].contains("\\\"record\\\":")
            && replies[5].contains("\"isError\":false"),
        "symbols on success contain only the index: {}",
        replies[5]
    );
    assert!(
        replies[6].contains("\\\"record\\\":\\\"version\\\"")
            && replies[6].contains("\\\"record\\\":\\\"diagnostic\\\"")
            && replies[6].contains("\\\"record\\\":\\\"totals\\\"")
            && !replies[6].contains("\\\"schema_version\\\":")
            && replies[6].contains("\"isError\":false"),
        "compiler errors are returned as symbol tool diagnostic records: {}",
        replies[6]
    );
    Ok(())
}

struct Editor {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u32,
}

impl Editor {
    fn start() -> Result<Self, Box<dyn Error>> {
        let mut child = mo("lsp")?;
        let stdin = child.stdin.take().ok_or("stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("stdout")?);
        let mut editor = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let capabilities = editor.request("initialize", "{}")?;
        assert!(capabilities.contains("\"hoverProvider\":true"));
        Ok(editor)
    }

    fn send(&mut self, body: &str) -> Result<(), Box<dyn Error>> {
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len())?;
        Ok(self.stdin.flush()?)
    }

    fn read(&mut self) -> Result<String, Box<dyn Error>> {
        let mut length = 0;
        loop {
            let mut line = String::new();
            if self.stdout.read_line(&mut line)? == 0 {
                return Err("mo lsp closed its output".into());
            }
            if line.trim().is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length:") {
                length = value.trim().parse()?;
            }
        }
        let mut body = vec![0; length];
        self.stdout.read_exact(&mut body)?;
        Ok(String::from_utf8(body)?)
    }

    fn request(&mut self, method: &str, params: &str) -> Result<String, Box<dyn Error>> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"{method}\",\"params\":{params}}}"
        ))?;
        loop {
            let reply = self.read()?;
            if reply.contains(&format!("\"id\":{id},")) {
                return Ok(reply);
            }
        }
    }

    fn notify(&mut self, method: &str, params: &str) -> Result<String, Box<dyn Error>> {
        self.send(&format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"{method}\",\"params\":{params}}}"
        ))?;
        self.read()
    }

    fn open(&mut self, file: &Path, text: &str) -> Result<String, Box<dyn Error>> {
        self.notify(
            "textDocument/didOpen",
            &format!(
                "{{\"textDocument\":{{\"uri\":\"file://{}\",\"text\":{}}}}}",
                file.display(),
                json_text(text)
            ),
        )
    }

    fn change(&mut self, file: &Path, text: &str) -> Result<String, Box<dyn Error>> {
        self.notify(
            "textDocument/didChange",
            &format!(
                "{{\"textDocument\":{{\"uri\":\"file://{}\"}},\"contentChanges\":[{{\"text\":{}}}]}}",
                file.display(),
                json_text(text)
            ),
        )
    }

    fn at(
        &mut self,
        method: &str,
        file: &Path,
        line: u32,
        character: u32,
    ) -> Result<String, Box<dyn Error>> {
        self.request(
            method,
            &format!(
                "{{\"textDocument\":{{\"uri\":\"file://{}\"}},\"position\":{{\"line\":{line},\"character\":{character}}}}}",
                file.display()
            ),
        )
    }

    fn finish(mut self) -> Result<(), Box<dyn Error>> {
        self.request("shutdown", "null")?;
        self.send("{\"jsonrpc\":\"2.0\",\"method\":\"exit\"}")?;
        assert_eq!(
            self.child.wait()?.code(),
            Some(0),
            "exit after shutdown is 0"
        );
        Ok(())
    }
}

#[test]
fn lsp_checks_unsaved_text_and_answers_position_queries() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("lsp")?;
    let file = dir.join("main.mo");
    fs::write(&file, "module Main\n")?;
    let mut editor = Editor::start()?;

    let opened = editor.open(&file, PROGRAM)?;
    assert!(
        opened.contains("\"code\":\"example\"")
            && opened.contains("this example failed: 6 is not 7")
            && opened.contains("\"start\":{\"line\":5,\"character\":4}"),
        "the failing example in the unsaved text is marked where it is written: {opened}"
    );

    let hover = editor.at("textDocument/hover", &file, 13, 23)?;
    assert!(
        hover.contains("```mo\\nInt\\n```")
            && hover.contains("\"start\":{\"line\":13,\"character\":22}"),
        "columns count UTF-16 units, so the emoji is two: {hover}"
    );
    let definition = editor.at("textDocument/definition", &file, 12, 11)?;
    assert!(
        definition.contains(
            "\"start\":{\"line\":2,\"character\":3},\"end\":{\"line\":2,\"character\":9}"
        ),
        "double is defined on line 3: {definition}"
    );
    let uses = editor.at("textDocument/references", &file, 2, 4)?;
    assert_eq!(uses.matches("\"uri\":").count(), 4, "{uses}");

    let broken = PROGRAM
        .replace("n * 2", "n * \"x\"")
        .replace("  total = double(21)", "      total = double(21)");
    let changed = editor.change(&file, &broken)?;
    assert!(
        changed.contains("\"code\":\"E0053\"")
            && changed.contains("\"start\":{\"line\":8,\"character\":6}"),
        "the type error is reported at the text literal: {changed}"
    );
    let formatted = editor.request(
        "textDocument/formatting",
        &format!(
            "{{\"textDocument\":{{\"uri\":\"file://{}\"}}}}",
            file.display()
        ),
    )?;
    assert!(
        formatted.contains("\\n  total = double(21)\\n"),
        "formatting restores the indentation: {formatted}"
    );

    let closed = editor.notify(
        "textDocument/didClose",
        &format!(
            "{{\"textDocument\":{{\"uri\":\"file://{}\"}}}}",
            file.display()
        ),
    )?;
    assert!(closed.contains("\"diagnostics\":[]"), "{closed}");
    editor.finish()
}

#[test]
fn lsp_reads_an_imported_module_from_its_unsaved_text() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("lsp-import")?;
    let helper = dir.join("helper.mo");
    let main = dir.join("main.mo");
    let helper_text = "module Helper\nexpose answer\n\nfn answer() : Int\n  42\nend\n";
    let main_text = "module Main\nuse Helper\n\nfn main(console: Console) : Unit\n  console.print(\"#{Helper.answer() + 1}\")\nend\n";
    fs::write(&helper, helper_text)?;
    fs::write(&main, main_text)?;
    let mut editor = Editor::start()?;

    let clean = editor.open(&main, main_text)?;
    assert!(clean.contains("\"diagnostics\":[]"), "{clean}");
    editor.open(&helper, &helper_text.replace("Int\n  42", "Text\n  \"42\""))?;
    let after = editor.read()?;
    assert!(
        after.contains("main.mo") && after.contains("\"code\":\"E00"),
        "main is rechecked against the helper's unsaved return type: {after}"
    );
    editor.finish()
}

#[test]
fn lsp_offers_compiler_fixes_and_survives_an_example_that_never_ends() -> Result<(), Box<dyn Error>>
{
    let dir = temp_dir("lsp-fix")?;
    let file = dir.join("main.mo");
    fs::write(&file, "module Main\n")?;
    let mut editor = Editor::start()?;

    let unused = "module Main\n\nfn main(console: Console) : Unit\n  spare = 1\n  console.print(\"hi\")\nend\n";
    let opened = editor.open(&file, unused)?;
    assert!(opened.contains("\"code\":\"E0052\""), "{opened}");
    let actions = editor.request(
        "textDocument/codeAction",
        &format!(
            "{{\"textDocument\":{{\"uri\":\"file://{}\"}},\"range\":{{\"start\":{{\"line\":3,\"character\":0}},\"end\":{{\"line\":3,\"character\":9}}}}}}",
            file.display()
        ),
    )?;
    assert!(
        actions.contains("\"kind\":\"quickfix\"")
            && actions.contains("\"start\":{\"line\":3,\"character\":2},\"end\":{\"line\":3,\"character\":2}},\"newText\":\"_\""),
        "the fix inserts an underscore before the unused name: {actions}"
    );

    let spinning = "module Main\n\nfn spin(n: Int) : Int\n  examples\n    spin(1) == 2\n  end\n\n  var total = n\n  while true\n    total += 1\n  end\n  total\nend\n";
    let started = Instant::now();
    let interrupted = editor.change(&file, spinning)?;
    assert!(
        interrupted.contains("example interrupted before its outcome was known"),
        "{interrupted}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the editor is not held by the loop"
    );
    editor.finish()
}

#[test]
fn lsp_completes_and_renames_in_a_broken_workspace() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("lsp-complete")?;
    let file = dir.join("main.mo");
    let helper = dir.join("helper.mo");
    fs::write(
        &helper,
        "module Helper\nexpose add\nfn add(x: Int, y: Int) : Int\n  x + y\nend\n",
    )?;
    let text = "module Main\nuse Helper\nstruct User\n  age: Int\nend\nfn answer(user: User) : Int\n  result = Helper.add(user.age, 2)\n  result\nend\n";
    fs::write(&file, text)?;
    let mut editor = Editor::start()?;
    editor.open(&file, text)?;
    let broken = text.replace(
        "  result\nend\n",
        "  user.\n  Helper.add(result,\n  Text.split(\"a,b\",\n",
    );
    assert!(
        editor
            .change(&file, &broken)?
            .contains("expected a member after .")
    );
    let completion = editor.at("textDocument/completion", &file, 7, 7)?;
    assert!(completion.contains(r#""label":"age""#), "{completion}");
    let signature = editor.at("textDocument/signatureHelp", &file, 8, 20)?;
    assert!(
        signature.contains(r#""activeParameter":1"#) && signature.contains("add(x: Int, y: Int)"),
        "{signature}"
    );
    let native_sig = editor.at("textDocument/signatureHelp", &file, 9, 19)?;
    assert!(
        native_sig.contains(r#""activeParameter":1"#)
            && native_sig.contains("split(text: Text, separator: Text)"),
        "{native_sig}"
    );
    let uri = format!("file://{}", file.display());
    let symbols = editor.request(
        "textDocument/documentSymbol",
        &format!(r#"{{"textDocument":{{"uri":{}}}}}"#, json_text(&uri)),
    )?;
    assert!(symbols.contains(r#""name":"answer""#), "{symbols}");
    let workspace = editor.request("workspace/symbol", r#"{"query":"add"}"#)?;
    assert!(workspace.contains(r#""name":"add""#), "{workspace}");
    let prepared = editor.at("textDocument/prepareRename", &file, 6, 19)?;
    assert!(!prepared.contains(r#""result":null"#), "{prepared}");
    let renamed = editor.request("textDocument/rename", &format!(
        r#"{{"textDocument":{{"uri":{}}},"position":{{"line":6,"character":19}},"newName":"sum"}}"#,
        json_text(&uri)
    ))?;
    for expected in ["main.mo", "helper.mo", r#""newText":"sum""#] {
        assert!(renamed.contains(expected), "{renamed}");
    }
    editor.finish()
}

#[test]
fn mcp_renames_without_writing_and_keeps_partial_types() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("mcp-rename")?;
    let file = dir.join("main.mo");
    let text =
        "module Main\nfn first(x: Int) : Int\n  x\nend\nfn second() : Int\n  first(1)\nend\n";
    fs::write(&file, text)?;
    let path = json_text(&file.to_string_lossy());
    let mut child = mo("mcp")?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"mo_rename","arguments":{{"file":{path},"line":2,"column":5,"newName":"identity"}}}}}}"#
    )?;
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"mo_symbols","arguments":{{"file":{path}}}}}}}"#
    )?;
    drop(stdin);
    let stdout = String::from_utf8(child.wait_with_output()?.stdout)?;
    assert_eq!(
        stdout.matches(r#"\"newText\":\"identity\""#).count(),
        2,
        "{stdout}"
    );
    assert!(stdout.contains(r#"\"schema_version\":1"#), "{stdout}");
    assert_eq!(fs::read_to_string(file)?, text);
    Ok(())
}

#[test]
fn lsp_answers_hover_and_formatting_without_blocking_on_spinning_example()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("lsp-nonblocking")?;
    let file = dir.join("main.mo");
    let initial = "module Main\n\nfn ok(n: Int) : Int\n  n\nend\n";
    let spinning = "module Main\n\nfn spin(n: Int) : Int\n  examples\n    spin(1) == 2\n  end\n\n      var total = n\n  while true\n    total += 1\n  end\n  total\nend\n";
    fs::write(&file, initial)?;
    let mut editor = Editor::start()?;
    let opened = editor.open(&file, initial)?;
    assert!(opened.contains("\"diagnostics\":[]"), "{opened}");

    editor.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/didChange\",\"params\":{{\"textDocument\":{{\"uri\":\"file://{}\"}},\"contentChanges\":[{{\"text\":{}}}]}}}}",
        file.display(),
        json_text(spinning)
    ))?;
    std::thread::sleep(Duration::from_millis(100));

    let hover_id = editor.next_id;
    editor.next_id += 1;
    editor.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{hover_id},\"method\":\"textDocument/hover\",\"params\":{{\"textDocument\":{{\"uri\":\"file://{}\"}},\"position\":{{\"line\":11,\"character\":3}}}}}}",
        file.display()
    ))?;
    let fmt_id = editor.next_id;
    editor.next_id += 1;
    editor.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{fmt_id},\"method\":\"textDocument/formatting\",\"params\":{{\"textDocument\":{{\"uri\":\"file://{}\"}}}}}}",
        file.display()
    ))?;

    let first = editor.read()?;
    let second = editor.read()?;
    let third = editor.read()?;

    assert!(
        first.contains(&format!("\"id\":{hover_id},")) && first.contains("```mo\\nInt\\n```"),
        "hover must be answered before spinning example diagnostics: {first}"
    );
    assert!(
        second.contains(&format!("\"id\":{fmt_id},")) && second.contains("\\n  var total = n\\n"),
        "formatting must be answered before spinning example diagnostics: {second}"
    );
    assert!(
        third.contains("textDocument/publishDiagnostics")
            && third.contains("example interrupted before its outcome was known"),
        "background example worker must publish diagnostics after UI replies: {third}"
    );
    editor.finish()
}
