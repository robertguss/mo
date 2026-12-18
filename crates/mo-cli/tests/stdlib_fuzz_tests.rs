#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use mo_base::{DiagBag, SourceMap};
use mo_bytecode::load as load_bytecode;
use mo_check::{LibraryMode, LoadOptions, check_program, load_bundle_with_library};
use mo_codegen::compile_services;
use mo_core::check_program as check_core_program;
use mo_def::limits::{MO_LIMIT_MCP_REQUEST_WORK, MO_SOURCE_STACK_SIZE};
use mo_heap::Value;
use mo_host::HostContext;
use mo_lower::lower_for_tests;
use mo_vm::{Image, Limits, Outcome, Process};

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn next_u8(&mut self) -> u8 {
        (self.next_u64() & 0xff) as u8
    }
}

fn fuzz_scale() -> usize {
    std::env::var("MO_FUZZ_SCALE")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1)
        .min(100)
}

fn fuzz_seed(base: u64) -> u64 {
    std::env::var("MO_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(base, |v| base ^ v.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| manifest.to_path_buf(), Path::to_path_buf)
}

struct StdlibFuzzHarness {
    image: Image,
    fuzz_pure_fn: u32,
    fuzz_network_promise: u32,
}

fn describe_outcome(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Returned(_) => "Returned(unexpected)".to_string(),
        Outcome::Failed(d) => format!("Failed({})", d.reason),
        Outcome::Stopped(d) => format!("Stopped({})", d.reason),
    }
}

impl StdlibFuzzHarness {
    fn build() -> Result<Self, String> {
        let source = r#"module Main
use Json
use Toml
use Csv
use Url
use Compress
use Base64
use Ndjson
use Uuid
use Date
use Tz
use Regex
use Crypto
use Http
use Websocket
use Mcp
use HttpServer
use Cli
use Path
use Web

struct FuzzToolIn
  value: Option(Text)
end

struct FuzzToolOut
  ok: Bool
end

enum FuzzToolErr
  Rejected(reason: Text)
end

fn fuzz_pure(raw_bytes: Bytes, raw_text: Text) : Bool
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
  _ = Toml.parse(raw_text).ok?
  _ = Csv.parse(raw_text).ok?
  _ = Csv.parse_records(raw_text).ok?
  _ = Url.parse(raw_text).some?
  _ = Url.percent_decode(raw_text).some?
  _ = Url.decode_query(raw_text).some?
  _ = Compress.gunzip(raw_bytes, 4096).ok?
  _ = Compress.inflate(raw_bytes, 4096).ok?
  _ = Compress.zstd_decompress(raw_bytes, 4096).ok?
  _ = Compress.tar_unpack(raw_bytes, 4096).ok?
  _ = Base64.decode(raw_text).some?
  _ = Base64.decode_url(raw_text).some?
  _ = Bytes.from_hex(raw_text).some?
  _ = Bytes.from_base64url(raw_text).some?
  _ = Ndjson.parse(raw_text).ok?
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
  key = Crypto.sha256(raw_bytes)
  _ = Crypto.hmac_sha256(key, raw_bytes).size
  _ = Crypto.hkdf_sha256(raw_bytes, key, "ctx".bytes, 32).some?
  nonce = key.slice(0, 12)
  _ = Crypto.open(key, nonce, raw_bytes, "".bytes).ok?
  _ = Crypto.verify_password(raw_text, raw_text)
  _ = Crypto.verify_signature(Crypto.Ed25519, raw_bytes, raw_bytes, raw_bytes).ok?
  _ = HttpServer.parse_query_string(raw_text).size
  _ = Url.percent_decode_form(raw_text).some?
  srv = Mcp.server[Unit]("fuzz", "0.1").tool[Unit, FuzzToolIn, FuzzToolOut, FuzzToolErr](
    "probe",
    "Probe tool",
    fn(_c, _args)
      Ok(FuzzToolOut(ok: true))
    end
  )
  _ = Mcp.handle_json(srv, Unit, raw_text)
  cli_app = Cli.spec("fuzz", "Fuzz CLI").flag("verbose", Some('v'), "Verbose").option(
    "out",
    Some('o'),
    "FILE",
    "Output"
  ).subcommand(Cli.spec("run", "Run"))
  _ = Cli.parse(cli_app, raw_text.split(" ")).ok?
  _ = Path.normalize(raw_text).byte_count
  _ = Path.relative_to(raw_text, "/a/b").some?
  _ = Path.safe_relative?(raw_text)
  _ = Path.with_extension(raw_text, "txt").some?
  web_router = Web.new[Unit]().get(
    "/items/:id/*rest",
    fn(_c, wctx)
      HttpServer.text(200, wctx.tail)
    end
  )
  _ = Web.handle(web_router, Unit, HttpServer.get(raw_text)).status
  _ = Web.openapi_docs_html(raw_text).status
  true
end

fn run_network_parsers(
  net_raw: Network,
  net_chunked: Network,
  net_sse: Network,
  ws_raw: Network,
  ws_framed: Network
) : Bool
  _ = Http.get("http://example.org/a").max_body(4096).send(net_raw).ok?
  _ = Http.get("http://example.org/a").max_body(4096).send(net_chunked).ok?
  case Http.get("http://example.org/a").max_body(4096).open_stream(net_sse)
    Ok(stream):
      case Http.next_sse_event(stream)
        Ok((_, next_stream)): _ = Http.next_sse_event(next_stream).ok?
        Error(_): Unit
      end
    Error(_): Unit
  end
  _ = Websocket.connect(ws_raw, "ws://example.org/chat", 1.second).ok?
  case Websocket.connect(ws_framed, "ws://example.org/chat", 1.second)
    Ok(sock): _ = sock.next.ok?
    Error(_): Unit
  end
  true
end

fn fuzz_network(raw_bytes: Bytes) : Bool
  promise "fuzz_network"
    run_network_parsers(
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
"#;
        let mut sources = SourceMap::new();
        sources
            .add_bytes(b"main.mo".to_vec(), source.as_bytes().to_vec())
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
        let p = lowered
            .promises
            .iter()
            .find(|p| p.name.contains("fuzz_network"))
            .ok_or_else(|| "missing fuzz_network promise".to_string())?;
        Ok(Self {
            fuzz_pure_fn: find_fn("Main.fuzz_pure")?,
            fuzz_network_promise: find_fn(&p.name)?,
            image,
        })
    }

    fn run_iteration(&self, bytes: &[u8]) -> Result<(), String> {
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
        let bytes_arg = proc
            .heap()
            .alloc_bytes(bytes.to_vec())
            .map_err(|e| format!("alloc_bytes: {e:?}"))?;
        let text_arg = proc
            .heap()
            .alloc_text(text)
            .map_err(|e| format!("alloc_text: {e:?}"))?;
        let (pure_out, _) = proc.call_with_budget(
            self.fuzz_pure_fn,
            vec![bytes_arg, text_arg],
            MO_LIMIT_MCP_REQUEST_WORK * 4,
        );
        if !matches!(pure_out, Outcome::Returned(Value::Bool(true))) {
            return Err(format!(
                "fuzz_pure returned unexpected outcome: {}",
                describe_outcome(&pure_out)
            ));
        }

        let mut net_proc = Process::new(
            &self.image,
            limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let net_bytes_arg = net_proc
            .heap()
            .alloc_bytes(bytes.to_vec())
            .map_err(|e| format!("alloc_bytes net: {e:?}"))?;
        let (net_out, _) = net_proc.call_with_budget(
            self.fuzz_network_promise,
            vec![net_bytes_arg],
            MO_LIMIT_MCP_REQUEST_WORK * 4,
        );
        if !matches!(net_out, Outcome::Returned(Value::Int(0))) {
            return Err(format!(
                "fuzz_network returned unexpected outcome: {}",
                describe_outcome(&net_out)
            ));
        }
        Ok(())
    }
}

fn load_stdlib_seeds() -> Vec<Vec<u8>> {
    let mut seeds: Vec<Vec<u8>> = vec![
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"probe\",\"arguments\":{\"value\":\"hi\"}}}".to_vec(),
        b"[1, -0, 1e309, \"\\ud800\", {\"a\": 1, \"a\": 2}]".to_vec(),
        b"[section]\nkey = \"val\"\narr = [1, 2, { nested = true }]\n".to_vec(),
        b"a,b,c\r\n\"q\"\"1\",2,3\r\n4,5".to_vec(),
        b"https://user:pass@[::1]:8443/a/b?k=v%201&k=%ZZ#frag".to_vec(),
        b"550e8400-e29b-41d4-a716-446655440000".to_vec(),
        b"01ARZ3NDEKTSV4RRFFQ69G5FAV".to_vec(),
        b"2026-02-29T23:59:60.999999999+24:00".to_vec(),
        b"America/New_York".to_vec(),
        b"(a+)+$".to_vec(),
        b"$scrypt$ln=4,r=1,p=1$$d9ZXYjhleyA7GcpCwYoEl/FrSETjB0ro39/6P+3iFEL80Aad7QlI+DJqdToPyB8X6NPg+y4NNijPNeIMONGJBg".to_vec(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec(),
        b"5\r\nhello\r\n0\r\n\r\n".to_vec(),
        b"event: msg\nid: 1\ndata: line1\ndata: line2\n\n".to_vec(),
        vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff],
        vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x00, 0x01, 0x00, 0x00],
        vec![0x81, 0x05, b'h', b'e', b'l', b'l', b'o', 0x88, 0x02, 0x03, 0xe8],
    ];
    let dir = repo_root().join("fuzz/corpus/fuzz_stdlib_codecs");
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(bytes) = fs::read(&path)
                && bytes.len() <= 2048
            {
                seeds.push(bytes);
            }
        }
    }
    seeds
}

fn generate_structured_payload(rng: &mut SplitMix64) -> Vec<u8> {
    match rng.next_usize(6) {
        0 => {
            let depth = 1 + rng.next_usize(40);
            let mut out = Vec::with_capacity(depth * 2 + 8);
            for _ in 0..depth {
                out.push(if rng.next_usize(2) == 0 { b'[' } else { b'{' });
                if *out.last().unwrap_or(&b'[') == b'{' {
                    out.extend_from_slice(b"\"k\":");
                }
            }
            out.extend_from_slice(b"123");
            for _ in 0..depth {
                out.push(if rng.next_usize(2) == 0 { b']' } else { b'}' });
            }
            out
        }
        1 => {
            let mut out = b"HTTP/1.1 ".to_vec();
            out.extend_from_slice(format!("{} OK\r\n", 100 + rng.next_usize(500)).as_bytes());
            if rng.next_usize(2) == 0 {
                out.extend_from_slice(
                    format!("Content-Length: {}\r\n\r\n", rng.next_usize(32)).as_bytes(),
                );
            } else {
                out.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n");
            }
            out
        }
        2 => {
            let mut out = Vec::new();
            for i in 0..(1 + rng.next_usize(5)) {
                out.extend_from_slice(format!("k{i}=v%20{i}&").as_bytes());
            }
            out
        }
        3 => {
            let parts = ["(", ")", "[", "]", "+", "*", "?", "|", "\\d", "^", "$", "."];
            let mut out = Vec::new();
            for _ in 0..(1 + rng.next_usize(16)) {
                out.extend_from_slice(parts[rng.next_usize(parts.len())].as_bytes());
            }
            out
        }
        4 => {
            let mut out = Vec::new();
            for i in 0..(1 + rng.next_usize(4)) {
                out.extend_from_slice(format!("[t{i}]\na = {i}\nb = \"x\\n\"\n").as_bytes());
            }
            out
        }
        _ => {
            let len = rng.next_usize(64);
            let mut out = Vec::with_capacity(len);
            for _ in 0..len {
                out.push(rng.next_u8());
            }
            out
        }
    }
}

fn mutate_stdlib_input(rng: &mut SplitMix64, buf: &mut Vec<u8>, seeds: &[Vec<u8>]) {
    const TOKENS: &[&[u8]] = &[
        b"\x00",
        b"\xff\xfe",
        b"\r\n",
        b"\\uD800",
        b"\"\"",
        b"[[[[",
        b"{{{{",
        b"%ZZ",
        b"====",
        b"Transfer-Encoding: chunked\r\n",
        b"data: ",
        b"$scrypt$",
        b"2026-13-45T99:99:99Z",
    ];
    let edits = 1 + rng.next_usize(4);
    for _ in 0..edits {
        match rng.next_usize(6) {
            0 if !buf.is_empty() => {
                let pos = rng.next_usize(buf.len());
                buf[pos] ^= 1u8 << rng.next_usize(8);
            }
            1 if !buf.is_empty() => {
                let pos = rng.next_usize(buf.len());
                buf[pos] = rng.next_u8();
            }
            2 if !buf.is_empty() => {
                let a = rng.next_usize(buf.len());
                let len = 1 + rng.next_usize((buf.len() - a).min(16));
                buf.drain(a..a + len);
            }
            3 => {
                let tok = TOKENS[rng.next_usize(TOKENS.len())];
                let pos = rng.next_usize(buf.len() + 1);
                buf.splice(pos..pos, tok.iter().copied());
            }
            4 => {
                let other = &seeds[rng.next_usize(seeds.len())];
                if !other.is_empty() {
                    let a = rng.next_usize(other.len());
                    let len = 1 + rng.next_usize((other.len() - a).min(32));
                    let pos = rng.next_usize(buf.len() + 1);
                    buf.splice(pos..pos, other[a..a + len].iter().copied());
                }
            }
            _ if !buf.is_empty() => {
                let new_len = rng.next_usize(buf.len());
                buf.truncate(new_len);
            }
            _ => {}
        }
        if buf.len() > 2048 {
            buf.truncate(2048);
        }
    }
}

#[test]
fn fuzz_stdlib_parsers_and_codecs_never_defect() {
    let handle = std::thread::Builder::new()
        .name("mo-stdlib-fuzz".to_string())
        .stack_size(MO_SOURCE_STACK_SIZE as usize)
        .spawn(|| {
            let scale = fuzz_scale();
            let mut rng = SplitMix64(fuzz_seed(0x57d1_1b00_f022_1234));
            let harness = StdlibFuzzHarness::build().expect("stdlib fuzz harness must build");
            let seeds = load_stdlib_seeds();
            let iterations = 300usize * scale;

            for iter in 0..iterations {
                let mut buf = if iter % 3 == 0 {
                    generate_structured_payload(&mut rng)
                } else {
                    seeds[rng.next_usize(seeds.len())].clone()
                };
                if iter % 4 != 0 {
                    mutate_stdlib_input(&mut rng, &mut buf, &seeds);
                }
                let res = harness.run_iteration(&buf);
                assert!(
                    res.is_ok(),
                    "stdlib fuzz failed at iter={iter} input={:?}: {:?}",
                    &buf[..buf.len().min(128)],
                    res.err()
                );
            }
        })
        .expect("spawn stdlib fuzz thread");
    handle.join().expect("stdlib fuzz thread must not panic");
}
