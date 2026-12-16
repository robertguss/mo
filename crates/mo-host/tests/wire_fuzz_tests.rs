#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use mo_host::http_server::fuzz_parse_http_request;
use mo_host::websocket::{
    BINARY, CLOSE, MAX_MESSAGE, PING, PONG, Step, TEXT, WebSocketFramer, accept_key, close_frame,
    close_frame_with_reason, frame, masked_frame,
};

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

fn load_dir_seeds(rel: &str, out: &mut Vec<Vec<u8>>) {
    let dir = repo_root().join(rel);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    paths.sort();
    for path in paths {
        if let Ok(bytes) = fs::read(&path)
            && bytes.len() <= 8192
        {
            out.push(bytes);
        }
    }
}

fn mutate_bytes(rng: &mut SplitMix64, buf: &mut Vec<u8>, seeds: &[Vec<u8>], tokens: &[&[u8]]) {
    let edits = 1 + rng.next_usize(4);
    for _ in 0..edits {
        match rng.next_usize(7) {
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
                let len = 1 + rng.next_usize((buf.len() - a).min(24));
                buf.drain(a..a + len);
            }
            3 => {
                let tok = tokens[rng.next_usize(tokens.len())];
                let pos = rng.next_usize(buf.len() + 1);
                buf.splice(pos..pos, tok.iter().copied());
            }
            4 if !buf.is_empty() => {
                let a = rng.next_usize(buf.len());
                let len = 1 + rng.next_usize((buf.len() - a).min(32));
                let chunk = buf[a..a + len].to_vec();
                let pos = rng.next_usize(buf.len() + 1);
                buf.splice(pos..pos, chunk);
            }
            5 if !seeds.is_empty() => {
                let other = &seeds[rng.next_usize(seeds.len())];
                if !other.is_empty() {
                    let a = rng.next_usize(other.len());
                    let len = 1 + rng.next_usize((other.len() - a).min(48));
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
        if buf.len() > 8192 {
            buf.truncate(8192);
        }
    }
}

fn generate_structured_http(rng: &mut SplitMix64) -> Vec<u8> {
    const METHODS: &[&str] = &[
        "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "G\x00T",
    ];
    const PATHS: &[&str] = &[
        "/",
        "/health",
        "/items?a=1&b=two%20three&flag",
        "/../../etc/passwd",
        "http://localhost:8080/mcp",
        "*",
        "/events?retry=1000&id=%ZZ%2F",
    ];
    const VERSIONS: &[&str] = &["HTTP/1.1", "HTTP/1.0", "HTTP/2.0", "HTTP/0.9", "HTXP/1.1"];
    const HEADERS: &[(&str, &str)] = &[
        ("Host", "localhost:8080"),
        ("Host", "evil.example"),
        ("Host ", "space-before-colon"),
        ("Content-Length", "0"),
        ("Content-Length", "5"),
        ("Content-Length", "99999999999999999999"),
        ("Content-Length", "-1"),
        ("Content-Length", "5, 5"),
        ("Transfer-Encoding", "chunked"),
        ("Transfer-Encoding", "gzip, chunked"),
        ("Transfer-Encoding", "chunked, chunked"),
        ("Transfer-Encoding", "identity"),
        ("Connection", "keep-alive"),
        ("Connection", "close"),
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("Sec-WebSocket-Version", "13"),
        ("Expect", "100-continue"),
        ("Authorization", "Bearer tok_123"),
        ("Accept", "text/event-stream"),
        ("X-Bad", "val\x00nul"),
    ];
    const BODIES: &[&[u8]] = &[
        b"",
        b"hello",
        b"5\r\nhello\r\n0\r\n\r\n",
        b" 5\r\nhello\r\n0\r\n\r\n",
        b"5 ;ext=\"a\\\"b\"\r\nhello\r\n0\r\nTrailer: 1\r\n\r\n",
        b"7fffffff\r\nhi\r\n0\r\n\r\n",
        b"data: ping\n\nevent: update\nid: 7\ndata: {\"ok\":true}\n\n",
        b"GET /smuggled HTTP/1.1\r\nHost: internal\r\n\r\n",
    ];

    let mut out = Vec::with_capacity(256);
    let method = METHODS[rng.next_usize(METHODS.len())];
    let path = PATHS[rng.next_usize(PATHS.len())];
    let version = VERSIONS[rng.next_usize(VERSIONS.len())];
    let eol: &[u8] = if rng.next_usize(6) == 0 {
        b"\n"
    } else {
        b"\r\n"
    };

    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(path.as_bytes());
    out.push(b' ');
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(eol);

    let header_count = rng.next_usize(7);
    let mut header_pairs = Vec::with_capacity(header_count);
    for _ in 0..header_count {
        let (k, v) = HEADERS[rng.next_usize(HEADERS.len())];
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(eol);
        header_pairs.push((k.to_string(), v.to_string()));
    }
    out.extend_from_slice(eol);
    let body = BODIES[rng.next_usize(BODIES.len())];
    out.extend_from_slice(body);

    let _ = accept_key(method, &header_pairs);
    out
}

#[test]
fn fuzz_http_server_wire_parser_and_smuggling() {
    let scale = fuzz_scale();
    let mut rng = SplitMix64(fuzz_seed(0x4779_5e1f_0001_cafe));
    let mut seeds: Vec<Vec<u8>> = vec![
        b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
        b"POST /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec(),
        b"POST /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello!".to_vec(),
        b"POST /x HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n 5\r\nhello\r\n0\r\n\r\n".to_vec(),
        b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n".to_vec(),
        b"GET /sse HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\ndata: hello\n\n".to_vec(),
    ];
    load_dir_seeds("fuzz/corpus/fuzz_http_server", &mut seeds);
    load_dir_seeds("fuzz/corpus/fuzz_http", &mut seeds);

    const HTTP_TOKENS: &[&[u8]] = &[
        b"\r\n",
        b"\n",
        b"\r\n\r\n",
        b": ",
        b"Host: ",
        b"Content-Length: ",
        b"Transfer-Encoding: chunked\r\n",
        b"Connection: close\r\n",
        b"Expect: 100-continue\r\n",
        b"HTTP/1.1",
        b"HTTP/1.0",
        b"0\r\n\r\n",
        b"5\r\nhello\r\n",
        b"7fffffff\r\n",
        b" ;ext=1",
        b"\x00",
        b" \t",
        b"data: ",
    ];

    let iterations = 2_500usize * scale;
    for iter in 0..iterations {
        let mut buf = if iter % 3 == 0 {
            generate_structured_http(&mut rng)
        } else {
            seeds[rng.next_usize(seeds.len())].clone()
        };
        if iter % 4 != 0 {
            mutate_bytes(&mut rng, &mut buf, &seeds, HTTP_TOKENS);
        }
        fuzz_parse_http_request(&buf);
    }
}

fn generate_structured_ws(rng: &mut SplitMix64) -> Vec<u8> {
    let mut out = Vec::new();
    let frame_count = 1 + rng.next_usize(4);
    let mask_key = [rng.next_u8(), rng.next_u8(), rng.next_u8(), rng.next_u8()];
    let client_masked = rng.next_usize(2) == 0;
    for i in 0..frame_count {
        let opcode = match rng.next_usize(8) {
            0 => TEXT,
            1 => BINARY,
            2 => PING,
            3 => PONG,
            4 => CLOSE,
            5 => 0x0,
            6 => 0x3,
            _ => 0xF,
        };
        let payload_len = match rng.next_usize(5) {
            0 => 0,
            1 => 1 + rng.next_usize(16),
            2 => 126 + rng.next_usize(32),
            3 => 2,
            _ => 1 + rng.next_usize(130),
        };
        let mut payload = Vec::with_capacity(payload_len);
        if opcode == CLOSE && payload_len >= 2 {
            let codes: [u16; 9] = [0, 999, 1000, 1001, 1005, 1006, 1015, 3000, 5000];
            let code = codes[rng.next_usize(codes.len())];
            payload.extend_from_slice(&code.to_be_bytes());
            for _ in 2..payload_len {
                payload.push(b'a' + (rng.next_u8() % 26));
            }
        } else if opcode == TEXT {
            for _ in 0..payload_len {
                payload.push(if rng.next_usize(10) == 0 {
                    0xff
                } else {
                    b'a' + (rng.next_u8() % 26)
                });
            }
        } else {
            for _ in 0..payload_len {
                payload.push(rng.next_u8());
            }
        }

        let mut encoded = if client_masked {
            masked_frame(opcode, &payload, mask_key)
        } else {
            frame(opcode, &payload)
        };
        if i + 1 < frame_count && rng.next_usize(3) == 0 && !encoded.is_empty() {
            encoded[0] &= 0x7f;
        }
        if rng.next_usize(8) == 0 && !encoded.is_empty() {
            encoded[0] |= 1u8 << (4 + rng.next_usize(3));
        }
        out.extend_from_slice(&encoded);
    }
    out
}

fn drive_framer(bytes: &[u8], client: bool, chunk_size: Option<usize>) -> (usize, usize) {
    let mut framer = if client {
        WebSocketFramer::client()
    } else {
        WebSocketFramer::default()
    };
    let mut messages = 0usize;
    let mut closes = 0usize;
    let mut buf = Vec::new();
    let chunks: Vec<&[u8]> = match chunk_size {
        Some(n) if n > 0 => bytes.chunks(n).collect(),
        _ => vec![bytes],
    };
    for chunk in chunks {
        buf.extend_from_slice(chunk);
        let mut steps = 0usize;
        while steps < 64 {
            let before = buf.len();
            let Some(step) = framer.step(&mut buf) else {
                break;
            };
            steps += 1;
            match step {
                Step::Message { payload, .. } => {
                    assert!(payload.len() <= MAX_MESSAGE);
                    messages += 1;
                }
                Step::Close { .. } => {
                    closes += 1;
                    return (messages, closes);
                }
                Step::Nothing | Step::Ping(_) | Step::Pong => {}
            }
            if buf.len() == before {
                break;
            }
        }
    }
    (messages, closes)
}

#[test]
fn fuzz_websocket_rfc6455_frame_decoder() {
    let scale = fuzz_scale();
    let mut rng = SplitMix64(fuzz_seed(0x0000_0064_55f0_22ee));
    let seeds: Vec<Vec<u8>> = vec![
        frame(TEXT, b"hello"),
        masked_frame(TEXT, b"hello masked", [0x37, 0xfa, 0x21, 0x3d]),
        frame(BINARY, &[0, 1, 2, 255]),
        masked_frame(PING, b"ping", [1, 2, 3, 4]),
        frame(PONG, b""),
        close_frame(1000),
        close_frame_with_reason(1001, "going away"),
        masked_frame(CLOSE, &1000u16.to_be_bytes(), [9, 8, 7, 6]),
        vec![
            0x01,
            0x82,
            1,
            2,
            3,
            4,
            b'h' ^ 1,
            b'i' ^ 2,
            0x80,
            0x81,
            5,
            6,
            7,
            8,
            b'!' ^ 5,
        ],
        vec![0x81, 0x7f, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01],
    ];
    const WS_TOKENS: &[&[u8]] = &[
        &[0x81, 0x00],
        &[0x81, 0x80, 0, 0, 0, 0],
        &[0x88, 0x02, 0x03, 0xe8],
        &[0x89, 0x00],
        &[0x8a, 0x00],
        &[0x00, 0x00],
        &[0x82, 0x7e, 0x00, 0x7e],
        &[0x82, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        &[0xff, 0xff],
    ];

    let iterations = 2_500usize * scale;
    let mut total_messages = 0usize;
    let mut total_closes = 0usize;

    for iter in 0..iterations {
        let mut buf = if iter % 2 == 0 {
            generate_structured_ws(&mut rng)
        } else {
            seeds[rng.next_usize(seeds.len())].clone()
        };
        if iter % 3 != 0 {
            mutate_bytes(&mut rng, &mut buf, &seeds, WS_TOKENS);
        }
        let chunk_opt = if iter % 5 == 0 {
            Some(1 + rng.next_usize(7))
        } else {
            None
        };
        let (m1, c1) = drive_framer(&buf, false, chunk_opt);
        let (m2, c2) = drive_framer(&buf, true, chunk_opt);
        total_messages += m1 + m2;
        total_closes += c1 + c2;
    }

    assert!(
        total_messages > 100,
        "expected >100 decoded ws messages, got {total_messages}"
    );
    assert!(
        total_closes > 100,
        "expected >100 ws close/error outcomes, got {total_closes}"
    );
}
