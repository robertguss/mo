#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use mo_base::{DiagBag, SourceMap};
use mo_bytecode::types::TypeTable;
use mo_bytecode::{TypeKind, disassemble, load as load_bytecode, write as write_bytecode};
use mo_check::{LibraryMode, LoadOptions, check_program, load_bundle_with_library};
use mo_cli::parse_cli;
use mo_codegen::{compile as compile_core, compile_services};
use mo_core::{
    CoreTextKind, check_program as check_core_program, detect_kind, parse_document, parse_program,
    parse_run, print_document,
};
use mo_def::limits::MO_SOURCE_STACK_SIZE;
use mo_heap::saved::{decode_message, decode_process_message, decode_value};
use mo_heap::{Heap, Value};
use mo_host::HostContext;
use mo_host::http_server::fuzz_parse_http_request;
use mo_host::websocket::{Step as WebSocketStep, WebSocketFramer};
use mo_lower::{lower_for_tests, lower_services};
use mo_prim::unicode16::display_width_bytes;
use mo_service::binary::bundle::read_bundle;
use mo_service::binary::compile_context::{read_compile_context, read_compile_metadata};
use mo_service::binary::export::{export_schema_digest, read_export};
use mo_service::binary::failure::read_failure_record;
use mo_service::binary::hex_decode_exact;
use mo_service::binary::log_record::{read_log_record, walk_log_record};
use mo_service::binary::upload::UploadStage;
use mo_service::mcp::http::{
    BodyBounds, BodyDecoder, HeaderLimits, body_plan, inspect_request, parse_headers, stream_plan,
};
use mo_service::mcp::{
    parse_fetch_page_wire, parse_overview_source_wire, parse_upgrade_wire, render_offline_value,
};
use mo_service::store::{StoreRecordKind, decode_frame};
use mo_service::upgrade::schema::{schema_root_name, synthesize_schema_sources};
use mo_syntax::{FormatOptions, format_module, parse_fragment, parse_module, read_header};
use mo_vm::{Image, Limits, Outcome, Process};

const DOMAIN_FUZZ_WORK_BUDGET: u64 = 20_000_000;

fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| manifest.to_path_buf(), Path::to_path_buf)
}

fn replay_mo_syntax(bytes: &[u8]) {
    let mut sources = SourceMap::new();
    let Ok(file) = sources.add_bytes(b"fuzz.mo".to_vec(), bytes.to_vec()) else {
        return;
    };
    let mut d1 = DiagBag::new();
    if let Some(parsed) = parse_module(&sources, file, &mut d1) {
        let _ = format_module(&parsed, FormatOptions::new(100, display_width_bytes));
    }
    let mut d2 = DiagBag::new();
    let _ = parse_fragment(&sources, file, &mut d2);
    let mut d3 = DiagBag::new();
    let _ = read_header(&sources, file, &mut d3);
}

fn replay_mo_frontend(bytes: &[u8], lower_and_codegen: bool) {
    replay_mo_syntax(bytes);
    let mut sources = SourceMap::new();
    if sources
        .add_bytes(b"main.mo".to_vec(), bytes.to_vec())
        .is_err()
    {
        return;
    }
    let opts = LoadOptions {
        library: LibraryMode::None,
        ..LoadOptions::default()
    };
    let mut diags = DiagBag::new();
    let Some(set) = load_bundle_with_library(&mut sources, &opts, &mut diags) else {
        return;
    };
    let Some(checked) = check_program(Some(&sources), set, &mut diags) else {
        return;
    };
    if lower_and_codegen {
        let mut ldiags = DiagBag::new();
        if let Some(lowered) = lower_services(&checked, Some(&sources), &mut ldiags) {
            let mut cdiags = DiagBag::new();
            let _ = check_core_program(&lowered.arena, &lowered.program, &mut cdiags);
            if let Some(wire) = compile_services(
                &lowered.arena,
                &lowered.program,
                Some(&lowered.services),
                &mut cdiags,
            ) {
                let _ = load_bytecode(&wire);
            }
        }
    }
}

fn replay_core_doc(bytes: &[u8], run_codegen: bool) {
    if let Some(kind) = detect_kind(bytes) {
        let mut diags = DiagBag::new();
        if let Some(parsed) = parse_document(kind, bytes, &mut diags) {
            let _ = print_document(&parsed.arena, &parsed.value);
        }
    }
    let mut d_prog = DiagBag::new();
    if let Some(p) = parse_program(bytes, &mut d_prog) {
        let mut cd = DiagBag::new();
        let ok = check_core_program(&p.arena, &p.value, &mut cd);
        if ok && run_codegen {
            let mut gd = DiagBag::new();
            if let Some(wire) = compile_core(&p.arena, &p.value, &mut gd) {
                let _ = load_bytecode(&wire);
            }
        }
    }
    let mut d_run = DiagBag::new();
    if let Some(r) = parse_run(bytes, &mut d_run) {
        let mut cd = DiagBag::new();
        let ok = check_core_program(&r.arena, &r.value.program, &mut cd);
        if ok && run_codegen {
            let mut gd = DiagBag::new();
            if let Some(wire) = compile_core(&r.arena, &r.value.program, &mut gd) {
                let _ = load_bytecode(&wire);
            }
        }
    }
    if bytes.len() <= 64 * 1024 {
        let mut d_lit = DiagBag::new();
        let _ = parse_document(CoreTextKind::Program, bytes, &mut d_lit);
    }
}

fn replay_protocol_rust(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let _ = parse_fetch_page_wire(&text);
    let _ = parse_upgrade_wire(&text);
    let _ = parse_overview_source_wire(&text);
    let _ = render_offline_value(bytes, 6144);
    if let Ok(head) = parse_headers(bytes, HeaderLimits::default()) {
        let auths = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        let _ = inspect_request(bytes, &head, &auths);
        let _ = stream_plan(bytes, &head);
        let _ = body_plan(bytes, &head, 65_536);
        let rest = bytes.get(head.after..).unwrap_or(&[]);
        let mut dec = BodyDecoder::chunked();
        let mut out = Vec::new();
        let _ = dec.feed(rest, BodyBounds::default(), &mut out);
    }
}

fn replay_upgrade_pages(bytes: &[u8]) {
    let total = if bytes.len() >= 4 {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize
    } else {
        bytes.len()
    };
    if let Some(mut stage) = UploadStage::open(total.min(1024 * 1024)) {
        let payload = if bytes.len() > 4 { &bytes[4..] } else { bytes };
        let _ = stage.push_page(0, payload);
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        let _ = hex_decode_exact::<32>(s);
    }
}

fn replay_websocket_frames(bytes: &[u8]) {
    for is_client in [false, true] {
        let mut framer = if is_client {
            WebSocketFramer::client()
        } else {
            WebSocketFramer::default()
        };
        let mut buf = bytes.to_vec();
        let mut steps = 0usize;
        while !buf.is_empty() && steps < 64 {
            let before = buf.len();
            let Some(step) = framer.step(&mut buf) else {
                break;
            };
            steps += 1;
            if matches!(step, WebSocketStep::Close { .. }) || buf.len() == before {
                break;
            }
        }
    }
}

fn replay_saved_state(bytes: &[u8], types: &TypeTable) {
    let mut slices: Vec<&[u8]> = vec![bytes];
    if let Some(pos) = bytes.windows(5).position(|w| w == b"MOSV\x01")
        && pos > 0
    {
        slices.push(&bytes[pos..]);
    }
    let heap = Heap::new(2 * 1024 * 1024);
    for slice in slices {
        let _ = export_schema_digest(slice);
        let _ = schema_root_name(slice);
        let _ = synthesize_schema_sources(slice);
        for (ty_idx, ty) in types.items.iter().enumerate().take(24) {
            if matches!(
                ty.kind,
                TypeKind::Bool | TypeKind::Int | TypeKind::Text | TypeKind::Bytes
            ) {
                let _ = decode_value(&heap, types, ty_idx as u32, slice);
                let _ = decode_message(&heap, types, ty_idx as u32, slice);
                let _ = decode_process_message(&heap, types, ty_idx as u32, slice);
            }
        }
    }
}

struct DomainHarness {
    image: Image,
    fuzz_codecs: u32,
    fuzz_http_client: u32,
    fuzz_http_request_parts: u32,
    fuzz_mcp_and_json: u32,
    fuzz_crypto: u32,
    fuzz_sqlite: u32,
}

impl DomainHarness {
    fn build() -> Result<Self, String> {
        let harness = r#"module Main
use Json
use Csv
use Toml
use Url
use Base64
use Crypto
use Ndjson
use Compress
use Uuid
use Date
use Tz
use Regex
use Http
use HttpServer
use Websocket
use Mcp

struct EchoIn
  text: Option(Text)
end

struct EchoOut
  echo: Text
end

enum EchoErr
  Rejected(reason: Text)
end

fn fuzz_codecs(raw_bytes: Bytes, raw_text: Text) : Bool
  case Json.parse(raw_text)
    Ok(Json.Number(num)):
      _ = num.to_int.some?
      _ = num.to_decimal.some?
      _ = num.to_float.some?
    else: Unit
  end
  _ = Csv.parse(raw_text).ok?
  _ = Csv.parse_records(raw_text).ok?
  _ = Toml.parse(raw_text).ok?
  _ = Url.parse(raw_text).some?
  _ = Url.percent_decode(raw_text).some?
  _ = Url.decode_query(raw_text).some?
  _ = Base64.decode(raw_text).some?
  _ = Base64.decode_url(raw_text).some?
  _ = Bytes.from_hex(raw_text).some?
  _ = Bytes.from_base64url(raw_text).some?
  _ = Ndjson.parse(raw_text).ok?
  _ = Compress.gunzip(raw_bytes, 65536).ok?
  _ = Compress.inflate(raw_bytes, 65536).ok?
  _ = Compress.zstd_decompress(raw_bytes, 65536).ok?
  _ = Compress.tar_unpack(raw_bytes, 65536).ok?
  _ = Crypto.verify_password(raw_text, raw_text)
  _ = Uuid.parse(raw_text).some?
  _ = Uuid.parse_ulid(raw_text).some?
  _ = Date.parse_iso(raw_text).some?
  _ = Time.parse(raw_text).some?
  _ = Tz.named(raw_text).some?
  case Regex.compile(raw_text)
    Ok(re):
      _ = re.find_all("abc 123\ndef").size
      _ = re.captures("abc 123\ndef").some?
      _ = re.replace_all("abc 123", "x").ok?
      _ = re.split("abc 123").size
    Error(_): Unit
  end
  true
end

fn run_http_client(
  net1: Network,
  net2: Network,
  net3: Network,
  ws_net1: Network,
  ws_net2: Network
) : Bool
  _ = Http.get("http://example.org/a").max_body(4096).send(net1).ok?
  _ = Http.get("http://example.org/a").max_body(4096).send(net2).ok?
  case Http.get("http://example.org/a").max_body(4096).open_stream(net3)
    Ok(stream):
      case Http.next_sse_event(stream)
        Ok((_, next_stream)): _ = Http.next_sse_event(next_stream).ok?
        Error(_): Unit
      end
    Error(_): Unit
  end
  _ = Websocket.connect(ws_net1, "ws://example.org/chat", 1.second).ok?
  case Websocket.connect(ws_net2, "ws://example.org/chat", 1.second)
    Ok(sock): _ = sock.next.ok?
    Error(_): Unit
  end
  true
end

fn fuzz_http_client(raw_bytes: Bytes) : Bool
  promise "fuzz_http_client"
    run_http_client(
      Network.fake({
        "example.org:80": {
          "GET /a HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n".bytes: raw_bytes
        }
      }),
      Network.fake({
        "example.org:80": {
          "GET /a HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n".bytes: "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".bytes.concat(
            raw_bytes
          )
        }
      }),
      Network.fake({
        "example.org:80": {
          "GET /a HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n".bytes: "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".bytes.concat(
            raw_bytes
          )
        }
      }),
      Network.fake({
        "example.org:80": {
          "GET /chat HTTP/1.1\r\nHost: example.org\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n".bytes: raw_bytes
        }
      }),
      Network.fake({
        "example.org:80": {
          "GET /chat HTTP/1.1\r\nHost: example.org\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n".bytes: "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n".bytes.concat(
            raw_bytes
          )
        }
      })
    )
  end
  raw_bytes.size >= 0
end

fn fuzz_http_request_parts(raw_text: Text) : Bool
  _ = Url.parse(raw_text).some?
  _ = Url.decode_query(raw_text).some?
  _ = HttpServer.parse_query_string(raw_text).size
  _ = HttpServer.percent_decode(raw_text, true).some?
  _ = Json.parse(raw_text).ok?
  true
end

fn fuzz_mcp_and_json(raw_text: Text) : Bool
  case Json.parse(raw_text)
    Ok(val):
      _ = val.to_text.bytes.size
      case val
        Json.Number(num):
          _ = num.to_int.some?
          _ = num.to_decimal.some?
          _ = num.to_float.some?
        else: Unit
      end
    Error(_): Unit
  end
  srv = Mcp.server[Unit]("fuzz", "0.1.0").tool[Unit, EchoIn, EchoOut, EchoErr](
    "echo",
    "Echo input",
    fn(_c, args)
      Ok(EchoOut(echo: args.text or ""))
    end
  )
  _ = Mcp.handle_json(srv, Unit, raw_text)
  wrapped = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"echo\",\"arguments\":#{raw_text}}}"
  _ = Mcp.handle_json(srv, Unit, wrapped)
  true
end

fn fuzz_crypto(raw_bytes: Bytes, raw_text: Text) : Bool
  key = Crypto.sha256(raw_bytes)
  _ = Crypto.hmac_sha256(key, raw_bytes).size
  _ = Crypto.hmac_sha1(key, raw_bytes).size
  _ = Crypto.hkdf_sha256(raw_bytes, key, "info".bytes, 32).some?
  nonce = key.slice(0, 12)
  case Crypto.seal(key, nonce, raw_bytes, "aad".bytes)
    Ok(ct): _ = Crypto.open(key, nonce, ct, "aad".bytes).ok?
    Error(_): Unit
  end
  _ = Crypto.open(key, nonce, raw_bytes, "aad".bytes).ok?
  _ = Crypto.verify_password(raw_text, raw_text)
  _ = Crypto.verify_password("", raw_text)
  _ = Crypto.verify_signature(Crypto.Ed25519, raw_bytes, raw_bytes, raw_bytes).ok?
  _ = Crypto.verify_signature(Crypto.Es256Asn1, raw_bytes, raw_bytes, raw_bytes).ok?
  _ = Crypto.verify_signature(Crypto.Es256Fixed, raw_bytes, raw_bytes, raw_bytes).ok?
  _ = Crypto.verify_signature(Crypto.Rs256, raw_bytes, raw_bytes, raw_bytes).ok?
  _ = Bytes.from_hex(raw_text).some?
  _ = Bytes.from_base64url(raw_text).some?
  _ = Base64.decode(raw_text).some?
  _ = Base64.decode_url(raw_text).some?
  true
end

fn run_sqlite(sql: Sqlite, raw_text: Text) : Bool
  case sql.open("fuzz.db")
    Ok(db):
      _ = db.exec_batch(raw_text).ok?
      _ = db.query(raw_text, []).ok?
      true
    Error(_): false
  end
end

fn fuzz_sqlite(raw_text: Text) : Bool
  promise "fuzz_sqlite"
    run_sqlite(Sqlite.in_memory(), raw_text)
  end
  raw_text.bytes.size >= 0
end
"#;
        let mut sources = SourceMap::new();
        sources
            .add_bytes(b"main.mo".to_vec(), harness.as_bytes().to_vec())
            .map_err(|e| format!("add_bytes: {e:?}"))?;
        let opts = LoadOptions {
            library: LibraryMode::Directory(repo_root().join("lib")),
            ..LoadOptions::default()
        };
        let mut diags = DiagBag::new();
        let diag_text = |d: &DiagBag| -> String {
            d.items()
                .iter()
                .map(|m| {
                    format!(
                        "{:?}@{:?}: {}",
                        m.code,
                        m.primary.span,
                        m.message.as_str_lossy()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let Some(set) = load_bundle_with_library(&mut sources, &opts, &mut diags) else {
            return Err(format!("load failed:\n{}", diag_text(&diags)));
        };
        let Some(checked) = check_program(Some(&sources), set, &mut diags) else {
            return Err(format!("check failed:\n{}", diag_text(&diags)));
        };
        let Some(lowered) = lower_for_tests(&checked, Some(&sources), &mut diags) else {
            return Err(format!("lower failed:\n{}", diag_text(&diags)));
        };
        if !check_core_program(&lowered.arena, &lowered.program, &mut diags) {
            return Err(format!("core check failed:\n{}", diag_text(&diags)));
        }
        let Some(wire) = compile_services(
            &lowered.arena,
            &lowered.program,
            Some(&lowered.services),
            &mut diags,
        ) else {
            return Err(format!("codegen failed:\n{}", diag_text(&diags)));
        };
        let bc = load_bytecode(&wire).map_err(|e| format!("load_bytecode: {e:?}"))?;
        let limits = Limits {
            heap_size: 16 * 1024 * 1024,
            ..Limits::default()
        };
        let image = Image::init(bc, limits).map_err(|e| format!("image init: {e:?}"))?;
        let find_fn = |name: &str| -> Result<u32, String> {
            image
                .file()
                .functions
                .iter()
                .position(|f| image.file().string(f.name) == name)
                .map(|idx| idx as u32)
                .ok_or_else(|| format!("missing function {name}"))
        };
        let find_promise = |enclosing: &str| -> Result<u32, String> {
            let p = lowered
                .promises
                .iter()
                .find(|p| p.name.contains(enclosing))
                .ok_or_else(|| {
                    let names: Vec<&str> =
                        lowered.promises.iter().map(|p| p.name.as_str()).collect();
                    format!("missing promise for {enclosing}; have {names:?}")
                })?;
            find_fn(&p.name)
        };
        Ok(Self {
            fuzz_codecs: find_fn("Main.fuzz_codecs")?,
            fuzz_http_client: find_promise("fuzz_http_client")?,
            fuzz_http_request_parts: find_fn("Main.fuzz_http_request_parts")?,
            fuzz_mcp_and_json: find_fn("Main.fuzz_mcp_and_json")?,
            fuzz_crypto: find_fn("Main.fuzz_crypto")?,
            fuzz_sqlite: find_promise("fuzz_sqlite")?,
            image,
        })
    }

    fn call_bytes_and_text(&self, fn_idx: u32, bytes: &[u8]) -> bool {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let limits = Limits {
            heap_size: 16 * 1024 * 1024,
            ..Limits::default()
        };
        let mut proc = Process::new(
            &self.image,
            limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let Ok(bytes_arg) = proc.heap().alloc_bytes(bytes.to_vec()) else {
            return false;
        };
        let Ok(text_arg) = proc.heap().alloc_text(text) else {
            return false;
        };
        let (outcome, _) =
            proc.call_with_budget(fn_idx, vec![bytes_arg, text_arg], DOMAIN_FUZZ_WORK_BUDGET);
        matches!(outcome, Outcome::Returned(Value::Bool(true)))
    }

    fn call_promise_bytes(&self, fn_idx: u32, bytes: &[u8]) -> bool {
        let limits = Limits {
            heap_size: 16 * 1024 * 1024,
            ..Limits::default()
        };
        let mut proc = Process::new(
            &self.image,
            limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let Ok(bytes_arg) = proc.heap().alloc_bytes(bytes.to_vec()) else {
            return false;
        };
        let (outcome, _) = proc.call_with_budget(fn_idx, vec![bytes_arg], DOMAIN_FUZZ_WORK_BUDGET);
        matches!(outcome, Outcome::Returned(Value::Int(0)))
    }

    fn call_promise_text(&self, fn_idx: u32, text: &str) -> bool {
        let limits = Limits {
            heap_size: 16 * 1024 * 1024,
            ..Limits::default()
        };
        let mut proc = Process::new(
            &self.image,
            limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let Ok(text_arg) = proc.heap().alloc_text(text.to_owned()) else {
            return false;
        };
        let (outcome, _) = proc.call_with_budget(fn_idx, vec![text_arg], DOMAIN_FUZZ_WORK_BUDGET);
        matches!(outcome, Outcome::Returned(Value::Int(0)))
    }

    fn call_text(&self, fn_idx: u32, text: &str) -> bool {
        let limits = Limits {
            heap_size: 16 * 1024 * 1024,
            ..Limits::default()
        };
        let mut proc = Process::new(
            &self.image,
            limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let Ok(text_arg) = proc.heap().alloc_text(text.to_owned()) else {
            return false;
        };
        let (outcome, _) = proc.call_with_budget(fn_idx, vec![text_arg], DOMAIN_FUZZ_WORK_BUDGET);
        matches!(outcome, Outcome::Returned(Value::Bool(true)))
    }
}

fn replay_http_client_seed(harness: &DomainHarness, bytes: &[u8]) -> bool {
    if !harness.call_promise_bytes(harness.fuzz_http_client, bytes) {
        return false;
    }
    if bytes.len() > 3 && !harness.call_promise_bytes(harness.fuzz_http_client, &bytes[3..]) {
        return false;
    }
    true
}

fn replay_crypto_seed(harness: &DomainHarness, bytes: &[u8]) -> bool {
    if !harness.call_bytes_and_text(harness.fuzz_crypto, bytes) {
        return false;
    }
    if bytes.len() > 1 && !harness.call_bytes_and_text(harness.fuzz_crypto, &bytes[1..]) {
        return false;
    }
    if let Some(pos) = bytes.windows(8).position(|w| w == b"$scrypt$")
        && !harness.call_bytes_and_text(harness.fuzz_crypto, &bytes[pos..])
    {
        return false;
    }
    true
}

fn replay_sqlite_seed(harness: &DomainHarness, bytes: &[u8]) -> bool {
    let full = String::from_utf8_lossy(bytes);
    if !harness.call_promise_text(harness.fuzz_sqlite, &full) {
        return false;
    }
    for segment in bytes.split(|&b| b == 0) {
        if segment.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(segment);
        if !harness.call_promise_text(harness.fuzz_sqlite, &text) {
            return false;
        }
        for kw in ["CREATE ", "SELECT ", "ATTACH ", "INSERT ", "PRAGMA "] {
            if let Some(idx) = text.find(kw)
                && idx > 0
                && !harness.call_promise_text(harness.fuzz_sqlite, &text[idx..])
            {
                return false;
            }
        }
    }
    true
}

fn replay_seed(dir_name: &str, bytes: &[u8], harness: &DomainHarness) -> bool {
    match dir_name {
        "fuzz_sources" | "fuzz_syntax" | "fuzz_grammar" => replay_mo_syntax(bytes),
        "fuzz_check" | "fuzz_bodies" | "fuzz_mutants" => {
            replay_mo_frontend(bytes, false);
        }
        "fuzz_program" | "fuzz_lower" => replay_mo_frontend(bytes, true),
        "fuzz_core_text" | "fuzz_core_check" => replay_core_doc(bytes, false),
        "fuzz_codegen" => replay_core_doc(bytes, true),
        "fuzz_bytecode_io" => {
            if let Ok(bc) = load_bytecode(bytes)
                && let Ok(rewritten) = write_bytecode(&bc)
            {
                let _ = disassemble(&rewritten);
            }
        }
        "fuzz_bytecode_io_large" => {
            let _ = load_bytecode(bytes);
        }
        "fuzz_artifact" | "fuzz_export" => {
            let _ = read_export(bytes);
        }
        "fuzz_bundle" => {
            let _ = read_bundle(bytes);
        }
        "fuzz_compile_context" => {
            let _ = read_compile_context(bytes);
            let _ = read_compile_metadata(bytes);
        }
        "fuzz_log_record" => {
            let _ = read_log_record(bytes);
            let _ = walk_log_record(bytes.len(), |off, dst| {
                if off + dst.len() > bytes.len() {
                    return false;
                }
                dst.copy_from_slice(&bytes[off..off + dst.len()]);
                true
            });
        }
        "fuzz_service_failure" => {
            let _ = read_failure_record(bytes);
        }
        "fuzz_service_log" => {
            let _ = decode_frame(StoreRecordKind::Log, bytes);
            let _ = read_log_record(bytes);
        }
        "fuzz_service_snapshot" => {
            let _ = decode_frame(StoreRecordKind::State, bytes);
            let _ = export_schema_digest(bytes);
        }
        "fuzz_saved_state" | "fuzz_upgrade_schema" => {
            let _ = read_compile_metadata(bytes);
            let _ = decode_frame(StoreRecordKind::State, bytes);
            replay_saved_state(bytes, &harness.image.file().types);
        }
        "fuzz_upgrade_pages" => replay_upgrade_pages(bytes),
        "fuzz_history" => {
            for kind in [
                StoreRecordKind::State,
                StoreRecordKind::Log,
                StoreRecordKind::FailureState,
                StoreRecordKind::FailureMessage,
            ] {
                let _ = decode_frame(kind, bytes);
            }
            let _ = read_failure_record(bytes);
            let _ = read_log_record(bytes);
        }
        "fuzz_cli" => {
            let argv: Vec<Vec<u8>> = bytes.split(|&b| b == 0).map(<[u8]>::to_vec).collect();
            let _ = parse_cli(&argv);
        }
        "fuzz_fetch" => {
            let _ = read_export(bytes);
            let _ = read_bundle(bytes);
            replay_protocol_rust(bytes);
        }
        "fuzz_http_server" => {
            fuzz_parse_http_request(bytes);
        }
        "fuzz_http" => {
            fuzz_parse_http_request(bytes);
            replay_websocket_frames(bytes);
            let text = String::from_utf8_lossy(bytes);
            return harness.call_text(harness.fuzz_http_request_parts, &text);
        }
        "fuzz_http_client" => {
            return replay_http_client_seed(harness, bytes);
        }
        "fuzz_protocol_server" => {
            fuzz_parse_http_request(bytes);
            replay_protocol_rust(bytes);
            if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let body = String::from_utf8_lossy(&bytes[pos + 4..]);
                return harness.call_text(harness.fuzz_mcp_and_json, &body);
            }
        }
        "fuzz_mcp_rpc" | "fuzz_mcp_number" | "fuzz_mcp_value" => {
            let text = String::from_utf8_lossy(bytes);
            return harness.call_text(harness.fuzz_mcp_and_json, &text);
        }
        "fuzz_mcp_views" => {
            replay_saved_state(bytes, &harness.image.file().types);
            replay_protocol_rust(bytes);
        }
        "fuzz_crypto" => {
            return replay_crypto_seed(harness, bytes);
        }
        "fuzz_sqlite" => {
            return replay_sqlite_seed(harness, bytes);
        }
        "fuzz_tls" => {
            fuzz_parse_http_request(bytes);
            replay_websocket_frames(bytes);
            return replay_http_client_seed(harness, bytes);
        }
        "fuzz_stdlib_codecs" => {
            return harness.call_bytes_and_text(harness.fuzz_codecs, bytes);
        }
        _ => return false,
    }
    true
}

#[test]
fn replay_all_fuzz_corpus_directories_without_panic() {
    let handle = std::thread::Builder::new()
        .name("mo-corpus-replay".to_string())
        .stack_size(MO_SOURCE_STACK_SIZE as usize)
        .spawn(|| {
            let corpus_root = repo_root().join("fuzz/corpus");
            let mut dirs: Vec<PathBuf> = fs::read_dir(&corpus_root)
                .expect("read fuzz/corpus")
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            assert!(
                dirs.len() >= 39,
                "expected >= 39 fuzz/corpus directories, found {}",
                dirs.len()
            );

            let harness = DomainHarness::build().expect("domain fuzz harness image");
            let mut total_files = 0usize;
            for dir in &dirs {
                let dir_name = dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .expect("utf-8 corpus dir name");
                let mut files: Vec<PathBuf> = fs::read_dir(dir)
                    .expect("read corpus dir")
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.is_file())
                    .collect();
                files.sort();
                assert!(!files.is_empty(), "empty corpus dir: {dir_name}");
                for file in &files {
                    let bytes = fs::read(file).expect("read corpus seed");
                    assert!(
                        replay_seed(dir_name, &bytes, &harness),
                        "corpus seed failed or unhandled in {dir_name}/{}",
                        file.file_name().and_then(|s| s.to_str()).unwrap_or("?")
                    );
                    total_files += 1;
                }
            }
            assert!(
                total_files >= 354,
                "expected >= 354 corpus seeds, replayed {total_files}"
            );
        })
        .expect("spawn corpus replay thread");
    handle.join().expect("corpus replay thread must not panic");
}
