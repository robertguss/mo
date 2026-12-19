#![forbid(unsafe_code)]

use mo_def::limits::MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES;

pub const TEXT: u8 = 0x1;
pub const BINARY: u8 = 0x2;
pub const PING: u8 = 0x9;
const CONTINUATION: u8 = 0x0;
pub const CLOSE: u8 = 0x8;
pub const PONG: u8 = 0xA;

const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub const MAX_MESSAGE: usize = MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as usize;
pub const MAX_WS_FRAGMENTS: usize = 1024;
pub const MAX_WS_BUF_BYTES: usize = 2 * MAX_MESSAGE + 14;

#[derive(Default)]
pub struct WebSocketFramer {
    partial: Option<(u8, Vec<u8>, usize)>,
    client: bool,
}

pub enum Step {
    Nothing,
    Pong,
    Ping(Vec<u8>),
    Message {
        payload: Vec<u8>,
        is_binary: bool,
    },
    Close {
        reply_code: u16,
        hook_code: u16,
        reason: String,
        protocol_error: bool,
    },
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

fn has_token(headers: &[(String, String)], name: &str, token: &str) -> bool {
    header(headers, name)
        .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
}

pub fn accept_key(method: &str, headers: &[(String, String)]) -> Option<String> {
    let key = header(headers, "sec-websocket-key")?;
    let asks = method == "GET"
        && has_token(headers, "upgrade", "websocket")
        && has_token(headers, "connection", "upgrade")
        && header(headers, "sec-websocket-version") == Some("13")
        && key.len() == 24;
    asks.then(|| expected_accept(key))
}

pub fn expected_accept(key: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{ACCEPT_GUID}").as_bytes(),
    );
    encode_base64(digest.as_ref())
}

pub fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    encode_frame(opcode, payload, None)
}

pub fn masked_frame(opcode: u8, payload: &[u8], key: [u8; 4]) -> Vec<u8> {
    encode_frame(opcode, payload, Some(key))
}

fn encode_frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(payload.len() + 14);
    bytes.push(0x80 | opcode);
    let mask_flag = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        len @ 0..=125 => bytes.push(mask_flag | len as u8),
        len @ 126..=0xffff => {
            bytes.push(mask_flag | 126);
            bytes.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            bytes.push(mask_flag | 127);
            bytes.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    if let Some(key) = mask {
        bytes.extend_from_slice(&key);
        bytes.extend(
            payload
                .iter()
                .zip(key.iter().cycle())
                .map(|(byte, mask)| byte ^ mask),
        );
    } else {
        bytes.extend_from_slice(payload);
    }
    bytes
}

pub fn close_frame(code: u16) -> Vec<u8> {
    frame(CLOSE, &code.to_be_bytes())
}

pub fn close_frame_with_reason(code: u16, reason: &str) -> Vec<u8> {
    let mut end = reason.len().min(123);
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    let mut payload = Vec::with_capacity(2 + end);
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(&reason.as_bytes()[..end]);
    frame(CLOSE, &payload)
}

struct TakenFrame {
    consumed: usize,
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

fn take_frame(buf: &[u8], client: bool) -> Result<Option<TakenFrame>, u16> {
    let [first, second, ..] = buf[..] else {
        return Ok(None);
    };
    let (fin, opcode) = (first & 0x80 != 0, first & 0x0F);
    let masked = second & 0x80 != 0;
    if first & 0x70 != 0 || masked == client {
        return Err(1002);
    }
    let (len, head) = match second & 0x7F {
        126 => match buf.get(2..4) {
            Some(bytes) => (u64::from(u16::from_be_bytes([bytes[0], bytes[1]])), 4),
            None => return Ok(None),
        },
        127 => match buf
            .get(2..10)
            .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        {
            Some(bytes) => (u64::from_be_bytes(bytes), 10),
            None => return Ok(None),
        },
        short => (u64::from(short), 2),
    };
    if (head == 4 && len < 126) || (head == 10 && len < 65536) || len >> 63 != 0 {
        return Err(1002);
    }
    if opcode >= CLOSE && (!fin || len > 125) {
        return Err(1002);
    }
    if len > MAX_MESSAGE as u64 {
        return Err(1009);
    }
    let start = head + if masked { 4 } else { 0 };
    let end = start + len as usize;
    if buf.len() < end {
        return Ok(None);
    }
    let payload = if masked {
        let mask = &buf[head..start];
        buf[start..end]
            .iter()
            .zip(mask.iter().cycle())
            .map(|(byte, key)| byte ^ key)
            .collect()
    } else {
        buf[start..end].to_vec()
    };
    Ok(Some(TakenFrame {
        consumed: end,
        fin,
        opcode,
        payload,
    }))
}

impl WebSocketFramer {
    pub fn client() -> Self {
        Self {
            partial: None,
            client: true,
        }
    }

    pub fn step(&mut self, buf: &mut Vec<u8>) -> Option<Step> {
        let (consumed, step) = self.step_slice(buf)?;
        if consumed > 0 {
            buf.drain(..consumed);
        }
        Some(step)
    }

    pub fn step_slice(&mut self, buf: &[u8]) -> Option<(usize, Step)> {
        let TakenFrame {
            consumed,
            fin,
            opcode,
            payload,
        } = match take_frame(buf, self.client) {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            Err(code) => {
                return Some((
                    0,
                    Step::Close {
                        reply_code: code,
                        hook_code: code,
                        reason: String::new(),
                        protocol_error: true,
                    },
                ));
            }
        };
        let step = match opcode {
            TEXT | BINARY | CONTINUATION => {
                let (orig_opcode, message, fragments) = match (opcode, self.partial.take()) {
                    (TEXT | BINARY, None) => (opcode, payload, 1usize),
                    (CONTINUATION, Some((orig, mut so_far, count))) => {
                        let next_count = count.saturating_add(1);
                        if next_count > MAX_WS_FRAGMENTS
                            || payload.len() > MAX_MESSAGE - so_far.len()
                        {
                            return Some((
                                consumed,
                                Step::Close {
                                    reply_code: 1009,
                                    hook_code: 1009,
                                    reason: String::new(),
                                    protocol_error: true,
                                },
                            ));
                        }
                        so_far.extend_from_slice(&payload);
                        (orig, so_far, next_count)
                    }
                    _ => {
                        return Some((
                            consumed,
                            Step::Close {
                                reply_code: 1002,
                                hook_code: 1002,
                                reason: String::new(),
                                protocol_error: true,
                            },
                        ));
                    }
                };
                if message.len() > MAX_MESSAGE {
                    Step::Close {
                        reply_code: 1009,
                        hook_code: 1009,
                        reason: String::new(),
                        protocol_error: true,
                    }
                } else if !fin {
                    self.partial = Some((orig_opcode, message, fragments));
                    Step::Nothing
                } else if orig_opcode == TEXT && std::str::from_utf8(&message).is_err() {
                    Step::Close {
                        reply_code: 1007,
                        hook_code: 1007,
                        reason: String::new(),
                        protocol_error: true,
                    }
                } else {
                    Step::Message {
                        payload: message,
                        is_binary: orig_opcode == BINARY,
                    }
                }
            }
            CLOSE => close_step(&payload),
            PING => Step::Ping(payload),
            PONG => Step::Pong,
            0x3..=0x7 => Step::Close {
                reply_code: 1003,
                hook_code: 1003,
                reason: String::new(),
                protocol_error: true,
            },
            _ => Step::Close {
                reply_code: 1002,
                hook_code: 1002,
                reason: String::new(),
                protocol_error: true,
            },
        };
        Some((consumed, step))
    }
}

fn close_step(payload: &[u8]) -> Step {
    let (reply_code, hook_code, reason, protocol_error) = match payload {
        [] => (1000, 1000, String::new(), false),
        [first, second, text @ ..] => {
            let code = u16::from_be_bytes([*first, *second]);
            if !matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
                (1002, 1002, String::new(), true)
            } else if let Ok(s) = std::str::from_utf8(text) {
                (code, code, s.to_owned(), false)
            } else {
                (1007, 1007, String::new(), true)
            }
        }
        [_] => (1002, 1002, String::new(), true),
    };
    Step::Close {
        reply_code,
        hook_code,
        reason,
        protocol_error,
    }
}

pub(crate) struct ClientFrames {
    framer: WebSocketFramer,
    buffered: Vec<u8>,
    mask_seed: u32,
    started: bool,
}

impl ClientFrames {
    pub(crate) fn new() -> Self {
        Self {
            framer: WebSocketFramer::client(),
            buffered: Vec::new(),
            mask_seed: 0x5445_5354,
            started: false,
        }
    }

    pub(crate) fn start(&mut self) {
        self.started = true;
    }

    pub(crate) fn started(&self) -> bool {
        self.started
    }

    pub(crate) fn next_fake_mask(&mut self) -> [u8; 4] {
        self.mask_seed = self.mask_seed.rotate_left(7).wrapping_add(0x9e37_79b9);
        self.mask_seed.to_be_bytes()
    }

    pub(crate) fn step(&mut self, incoming: &[u8]) -> Option<(i64, Vec<u8>)> {
        if incoming.len() > 2 * MAX_MESSAGE + 14 - self.buffered.len() {
            self.buffered.clear();
            return Some((0, 1009u16.to_be_bytes().to_vec()));
        }
        self.buffered.extend_from_slice(incoming);
        loop {
            let result = match self.framer.step(&mut self.buffered)? {
                Step::Nothing => continue,
                Step::Pong => (i64::from(PONG), Vec::new()),
                Step::Ping(payload) => (i64::from(PING), payload),
                Step::Message { payload, is_binary } => {
                    (i64::from(if is_binary { BINARY } else { TEXT }), payload)
                }
                Step::Close {
                    hook_code,
                    protocol_error,
                    ..
                } => {
                    self.buffered.clear();
                    let tag = if protocol_error { 0 } else { i64::from(CLOSE) };
                    (tag, hook_code.to_be_bytes().to_vec())
                }
            };
            return Some(result);
        }
    }
}

pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0u32, u32::from);
        let b2 = chunk.get(2).copied().map_or(0u32, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(first: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [7u8, 11, 13, 17];
        let mut out = frame(first & 0x0F, payload);
        out[0] = first;
        out[1] |= 0x80;
        let head = out.len() - payload.len();
        out.splice(head..head, mask);
        for (i, byte) in out[head + 4..].iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        out
    }

    #[test]
    fn the_accept_key_is_the_one_rfc_6455_gives_for_its_sample_handshake() {
        let headers = [
            ("Upgrade", "WebSocket"),
            ("Connection", "keep-alive, Upgrade"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(
            accept_key("GET", &headers).as_deref(),
            Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
        );
        assert_eq!(accept_key("POST", &headers), None);
        assert_eq!(accept_key("GET", &headers[..3]), None);
    }

    #[test]
    fn frames_arrive_in_pieces_and_messages_span_fragments_for_text_and_binary() {
        let mut socket = WebSocketFramer::default();
        let long = "é".repeat(100);
        let mut wire = masked(0x01, b"he");
        wire.extend(masked(0x89, b"p"));
        wire.extend(masked(0x80, b"llo"));
        wire.extend(masked(0x81, long.as_bytes()));
        wire.extend(masked(0x02, &[0xFF, 0x00]));
        wire.extend(masked(0x8A, b"pong-ok"));
        wire.extend(masked(0x80, &[0xFE, 0x01]));
        let mut buf = Vec::new();
        let mut seen = Vec::new();
        for byte in wire {
            buf.push(byte);
            while let Some(step) = socket.step(&mut buf) {
                seen.push(match step {
                    Step::Nothing => "nothing".to_string(),
                    Step::Pong => "pong".to_string(),
                    Step::Ping(payload) => format!("send {:?}", frame(PONG, &payload)),
                    Step::Message { payload, is_binary } => {
                        if is_binary {
                            format!("bin {payload:?}")
                        } else {
                            String::from_utf8(payload).unwrap_or_default()
                        }
                    }
                    Step::Close {
                        reply_code,
                        hook_code,
                        ..
                    } => format!("close {reply_code}:{hook_code}"),
                });
            }
        }
        assert_eq!(
            seen,
            [
                "nothing",
                "send [138, 1, 112]",
                "hello",
                long.as_str(),
                "nothing",
                "pong",
                "bin [255, 0, 254, 1]",
            ]
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn a_frame_that_breaks_the_protocol_closes_with_its_code() {
        let close = |wire: Vec<u8>| {
            let mut socket = WebSocketFramer::default();
            let mut buf = wire;
            match socket.step(&mut buf) {
                Some(Step::Close {
                    reply_code,
                    hook_code,
                    ..
                }) => (reply_code, hook_code),
                _ => (0, 0),
            }
        };
        let mut unmasked = masked(0x81, b"hi");
        unmasked[1] &= 0x7F;
        assert_eq!(close(unmasked), (1002, 1002));
        assert_eq!(close(masked(0xC1, b"hi")), (1002, 1002));
        assert_eq!(close(masked(0x80, b"hi")), (1002, 1002));
        assert_eq!(close(masked(0x83, b"hi")), (1003, 1003));
        assert_eq!(close(masked(0x81, &[0xFF, 0xFE])), (1007, 1007));
        assert_eq!(close(masked(0x88, &1001u16.to_be_bytes())), (1001, 1001));
        let mut huge = masked(0x81, &vec![b'a'; MAX_MESSAGE + 1]);
        huge.truncate(14);
        assert_eq!(close(huge), (1009, 1009));

        let mut bin_frag = masked(0x02, &[0xFF]);
        bin_frag.extend(masked(0x80, &[0xFE]));
        let mut framer = WebSocketFramer::default();
        assert!(matches!(framer.step(&mut bin_frag), Some(Step::Nothing)));
        assert!(matches!(
            framer.step(&mut bin_frag),
            Some(Step::Message {
                payload,
                is_binary: true
            }) if payload == vec![0xFF, 0xFE]
        ));
    }

    #[test]
    fn continuation_fragment_flood_exceeding_cap_closes_with_1009() {
        let mut ok_wire = masked(0x01, b"a");
        for _ in 1..(MAX_WS_FRAGMENTS - 1) {
            ok_wire.extend(masked(0x00, b""));
        }
        ok_wire.extend(masked(0x80, b"b"));
        let mut framer = WebSocketFramer::default();
        let mut final_msg = None;
        while let Some(step) = framer.step(&mut ok_wire) {
            if let Step::Message { payload, .. } = step {
                final_msg = Some(payload);
            }
        }
        assert_eq!(final_msg.as_deref(), Some(&b"ab"[..]));

        let mut flood_wire = masked(0x01, b"");
        for _ in 0..MAX_WS_FRAGMENTS {
            flood_wire.extend(masked(0x00, b""));
        }
        let mut flood_framer = WebSocketFramer::default();
        let mut closed = None;
        while let Some(step) = flood_framer.step(&mut flood_wire) {
            if let Step::Close {
                reply_code,
                protocol_error,
                ..
            } = step
            {
                closed = Some((reply_code, protocol_error));
                break;
            }
        }
        assert_eq!(closed, Some((1009, true)));
    }
}
