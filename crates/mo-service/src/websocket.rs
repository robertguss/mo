#![forbid(unsafe_code)]

use std::sync::Arc;

use mo_def::limits::MO_LIMIT_API_WS_MESSAGE_BYTES;

pub(crate) const WEBSOCKET_HEADER: &str = "x-mo-websocket";

pub(crate) const TEXT: u8 = 0x1;
pub(crate) const BINARY: u8 = 0x2;
pub(crate) const PING: u8 = 0x9;
const CONTINUATION: u8 = 0x0;
const CLOSE: u8 = 0x8;
const PONG: u8 = 0xA;

const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_MESSAGE: usize = MO_LIMIT_API_WS_MESSAGE_BYTES as usize;

pub(crate) struct WebSocket {
    pub(crate) id: u64,
    pub(crate) _alive: Arc<()>,
    pub(crate) to: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) partial: Option<Vec<u8>>,
}

pub(crate) enum Step {
    Nothing,
    Send(Vec<u8>),
    Message(Vec<u8>),
    Close(u16),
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

pub(crate) fn accept_key(method: &str, headers: &[(String, String)]) -> Option<String> {
    let key = header(headers, "sec-websocket-key")?;
    let asks = method == "GET"
        && has_token(headers, "upgrade", "websocket")
        && has_token(headers, "connection", "upgrade")
        && header(headers, "sec-websocket-version") == Some("13")
        && key.len() == 24;
    asks.then(|| {
        let digest = ring::digest::digest(
            &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
            format!("{key}{ACCEPT_GUID}").as_bytes(),
        );
        crate::upgrade::commands::encode_base64(digest.as_ref())
    })
}

pub(crate) fn origin_allowed(headers: &[(String, String)], cors: Option<&str>) -> bool {
    let Some(origin) = header(headers, "origin") else {
        return true;
    };
    let same_host = origin.split_once("://").map(|(_, authority)| authority)
        == header(headers, "host").filter(|host| !host.is_empty());
    same_host || cors.is_some_and(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(origin))
}

pub(crate) fn message_headers(handshake: &[(String, String)]) -> Vec<(String, String)> {
    let dropped = |name: &str| {
        let name = name.to_ascii_lowercase();
        name.starts_with("sec-websocket-")
            || matches!(
                name.as_str(),
                "upgrade" | "connection" | "content-length" | "content-type" | "transfer-encoding"
            )
    };
    let mut headers: Vec<(String, String)> = handshake
        .iter()
        .filter(|(name, _)| !dropped(name))
        .cloned()
        .collect();
    headers.push((
        "Content-Type".to_string(),
        "text/plain; charset=utf-8".to_string(),
    ));
    headers
}

pub(crate) fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | opcode);
    match payload.len() {
        len @ 0..=125 => out.push(len as u8),
        len @ 126..=0xFFFF => {
            out.push(126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            out.push(127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

pub(crate) fn close_frame(code: u16) -> Vec<u8> {
    frame(CLOSE, &code.to_be_bytes())
}

fn take_frame(buf: &mut Vec<u8>) -> Result<Option<(bool, u8, Vec<u8>)>, u16> {
    let [first, second, ..] = buf[..] else {
        return Ok(None);
    };
    let (fin, opcode) = (first & 0x80 != 0, first & 0x0F);
    if first & 0x70 != 0 || second & 0x80 == 0 {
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
    if opcode >= CLOSE && (!fin || len > 125) {
        return Err(1002);
    }
    if len > MAX_MESSAGE as u64 {
        return Err(1009);
    }
    let start = head + 4;
    let end = start + len as usize;
    if buf.len() < end {
        return Ok(None);
    }
    let mask = [buf[head], buf[head + 1], buf[head + 2], buf[head + 3]];
    let payload = buf[start..end]
        .iter()
        .zip(mask.iter().cycle())
        .map(|(byte, key)| byte ^ key)
        .collect();
    buf.drain(..end);
    Ok(Some((fin, opcode, payload)))
}

impl WebSocket {
    pub(crate) fn step(&mut self, buf: &mut Vec<u8>) -> Option<Step> {
        let (fin, opcode, payload) = match take_frame(buf) {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            Err(code) => return Some(Step::Close(code)),
        };
        Some(match opcode {
            TEXT | CONTINUATION => {
                let message = match (opcode, self.partial.take()) {
                    (TEXT, None) => payload,
                    (CONTINUATION, Some(mut so_far)) => {
                        so_far.extend_from_slice(&payload);
                        so_far
                    }
                    _ => return Some(Step::Close(1002)),
                };
                if message.len() > MAX_MESSAGE {
                    Step::Close(1009)
                } else if !fin {
                    self.partial = Some(message);
                    Step::Nothing
                } else if std::str::from_utf8(&message).is_err() {
                    Step::Close(1007)
                } else {
                    Step::Message(message)
                }
            }
            BINARY => Step::Close(1003),
            CLOSE => Step::Close(1000),
            PING => Step::Send(frame(PONG, &payload)),
            PONG => Step::Nothing,
            _ => Step::Close(1002),
        })
    }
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
    fn frames_arrive_in_pieces_and_a_message_spans_fragments_around_a_ping() {
        let mut socket = WebSocket {
            id: 1,
            _alive: Arc::new(()),
            to: "/say".to_string(),
            headers: Vec::new(),
            partial: None,
        };
        let long = "é".repeat(100);
        let mut wire = masked(0x01, b"he");
        wire.extend(masked(0x89, b"p"));
        wire.extend(masked(0x80, b"llo"));
        wire.extend(masked(0x81, long.as_bytes()));
        let mut buf = Vec::new();
        let mut seen = Vec::new();
        for byte in wire {
            buf.push(byte);
            while let Some(step) = socket.step(&mut buf) {
                seen.push(match step {
                    Step::Nothing => "nothing".to_string(),
                    Step::Send(bytes) => format!("send {bytes:?}"),
                    Step::Message(bytes) => String::from_utf8(bytes).unwrap_or_default(),
                    Step::Close(code) => format!("close {code}"),
                });
            }
        }
        assert_eq!(
            seen,
            ["nothing", "send [138, 1, 112]", "hello", long.as_str()]
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn a_frame_that_breaks_the_protocol_closes_with_its_code() {
        let close = |wire: Vec<u8>| {
            let mut socket = WebSocket {
                id: 1,
                _alive: Arc::new(()),
                to: "/say".to_string(),
                headers: Vec::new(),
                partial: None,
            };
            let mut buf = wire;
            match socket.step(&mut buf) {
                Some(Step::Close(code)) => code,
                _ => 0,
            }
        };
        let mut unmasked = masked(0x81, b"hi");
        unmasked[1] &= 0x7F;
        assert_eq!(close(unmasked), 1002);
        assert_eq!(close(masked(0xC1, b"hi")), 1002);
        assert_eq!(close(masked(0x80, b"hi")), 1002);
        assert_eq!(close(masked(0x82, b"hi")), 1003);
        assert_eq!(close(masked(0x81, &[0xFF, 0xFE])), 1007);
        assert_eq!(close(masked(0x88, &1001u16.to_be_bytes())), 1000);
        let mut huge = masked(0x81, &vec![b'a'; MAX_MESSAGE + 1]);
        huge.truncate(14);
        assert_eq!(close(huge), 1009);
    }
}
