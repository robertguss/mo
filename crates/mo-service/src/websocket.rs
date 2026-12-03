#![forbid(unsafe_code)]

use mo_def::limits::MO_LIMIT_API_WS_MESSAGE_BYTES;

pub(crate) const TEXT: u8 = 0x1;
pub(crate) const BINARY: u8 = 0x2;
pub(crate) const PING: u8 = 0x9;
const CONTINUATION: u8 = 0x0;
const CLOSE: u8 = 0x8;
const PONG: u8 = 0xA;

const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub(crate) const MAX_MESSAGE: usize = MO_LIMIT_API_WS_MESSAGE_BYTES as usize;

#[derive(Default)]
pub(crate) struct WebSocketFramer {
    partial: Option<(u8, Vec<u8>)>,
}

pub(crate) enum Step {
    Nothing,
    Send(Vec<u8>),
    Message { payload: Vec<u8>, is_binary: bool },
    Close { reply_code: u16, hook_code: u16 },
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

pub(crate) fn valid_route_target(target: &str) -> bool {
    target.starts_with('/') && !target.bytes().any(|b| b.is_ascii_control() || b == b' ')
}

pub(crate) fn base_headers(handshake: &[(String, String)]) -> Vec<(String, String)> {
    let dropped = |name: &str| {
        let name = name.to_ascii_lowercase();
        name.starts_with("sec-websocket-")
            || matches!(
                name.as_str(),
                "upgrade" | "connection" | "content-length" | "content-type" | "transfer-encoding"
            )
    };
    handshake
        .iter()
        .filter(|(name, _)| !dropped(name))
        .cloned()
        .collect()
}

pub(crate) fn message_headers(
    base_handshake: &[(String, String)],
    is_binary: bool,
) -> Vec<(String, String)> {
    let mut headers = base_handshake.to_vec();
    headers.push((
        "Content-Type".to_string(),
        if is_binary {
            "application/octet-stream".to_string()
        } else {
            "text/plain; charset=utf-8".to_string()
        },
    ));
    headers
}

pub(crate) fn is_binary_content_type(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/octet-stream"))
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

impl WebSocketFramer {
    pub(crate) fn step(&mut self, buf: &mut Vec<u8>) -> Option<Step> {
        let (fin, opcode, payload) = match take_frame(buf) {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            Err(code) => {
                return Some(Step::Close {
                    reply_code: code,
                    hook_code: code,
                });
            }
        };
        Some(match opcode {
            TEXT | BINARY | CONTINUATION => {
                let (orig_opcode, message) = match (opcode, self.partial.take()) {
                    (TEXT | BINARY, None) => (opcode, payload),
                    (CONTINUATION, Some((orig, mut so_far))) => {
                        so_far.extend_from_slice(&payload);
                        (orig, so_far)
                    }
                    _ => {
                        return Some(Step::Close {
                            reply_code: 1002,
                            hook_code: 1002,
                        });
                    }
                };
                if message.len() > MAX_MESSAGE {
                    Step::Close {
                        reply_code: 1009,
                        hook_code: 1009,
                    }
                } else if !fin {
                    self.partial = Some((orig_opcode, message));
                    Step::Nothing
                } else if orig_opcode == TEXT && std::str::from_utf8(&message).is_err() {
                    Step::Close {
                        reply_code: 1007,
                        hook_code: 1007,
                    }
                } else {
                    Step::Message {
                        payload: message,
                        is_binary: orig_opcode == BINARY,
                    }
                }
            }
            CLOSE => {
                let code = match payload.as_slice() {
                    [] => 1000,
                    [_] => 1002,
                    [hi, lo, reason @ ..] => {
                        let code = u16::from_be_bytes([*hi, *lo]);
                        if !matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
                            1002
                        } else if std::str::from_utf8(reason).is_err() {
                            1007
                        } else {
                            code
                        }
                    }
                };
                Step::Close {
                    reply_code: code,
                    hook_code: code,
                }
            }
            PING => Step::Send(frame(PONG, &payload)),
            PONG => Step::Nothing,
            0x3..=0x7 => Step::Close {
                reply_code: 1003,
                hook_code: 1003,
            },
            _ => Step::Close {
                reply_code: 1002,
                hook_code: 1002,
            },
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
                    Step::Send(bytes) => format!("send {bytes:?}"),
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
                "nothing",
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

        // Invalid UTF-8 in a fragmented binary message is valid binary, not 1007.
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
}
