#![forbid(unsafe_code)]

pub(crate) use mo_host::websocket::{
    BINARY, MAX_MESSAGE, PING, PONG, Step, TEXT, WebSocketFramer, accept_key, close_frame, frame,
};

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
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
