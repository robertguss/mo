use mo_def::limits::{
    MO_LIMIT_MCP_BODY_BYTES, MO_LIMIT_MCP_ENVELOPE_NODES, MO_LIMIT_MCP_PAYLOAD_NODES,
};

use crate::json::{JsonValue, find_json_field, parse_json_strict};

use super::http::is_token_byte;
use super::schema::PreparedCatalog;
use super::views::{VIEW_NAMES, valid_view_args, view_offset};

const MAX_MCP_JSON_DEPTH: usize = 128;

#[derive(Debug, Clone)]
pub struct RpcRequest {
    pub id: JsonValue,
    pub id_text: String,
    pub method: String,
    pub params: JsonValue,
}

#[derive(Debug, Clone)]
pub enum RpcAction {
    Reply {
        status: i32,
        body: String,
    },
    Session {
        body: String,
    },
    Call {
        request: RpcRequest,
        tool: usize,
        arguments: JsonValue,
    },
    Operator {
        request: RpcRequest,
        view: usize,
        arguments: JsonValue,
        offset: u64,
    },
}

#[must_use]
pub fn body_marks(bytes: &[u8]) -> Option<usize> {
    if bytes.len() as u64 > MO_LIMIT_MCP_BODY_BYTES {
        return None;
    }
    let mut count = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for &c in bytes {
        if quoted {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                quoted = false;
            }
        } else if c == b'"' {
            quoted = true;
        } else if matches!(c, b'[' | b'{' | b',') {
            count += 1;
        }
    }
    Some(count)
}

#[must_use]
pub fn rpc_result(id: JsonValue, value: JsonValue) -> JsonValue {
    JsonValue::Object(vec![
        ("jsonrpc".to_string(), JsonValue::string("2.0")),
        ("id".to_string(), id),
        ("result".to_string(), value),
    ])
}

#[must_use]
pub fn rpc_error(id: Option<JsonValue>, code: i64, message: &str) -> JsonValue {
    let mut entries = vec![
        ("jsonrpc".to_string(), JsonValue::string("2.0")),
        (
            "error".to_string(),
            JsonValue::Object(vec![
                ("code".to_string(), JsonValue::int(code)),
                ("message".to_string(), JsonValue::string(message)),
            ]),
        ),
    ];
    if let Some(id_val) = id {
        entries.push(("id".to_string(), id_val));
    }
    JsonValue::Object(entries)
}

fn protocol_error(id: Option<JsonValue>, code: i64, message: &str) -> RpcAction {
    let status = if code == -32700 || code == -32600 {
        400
    } else {
        200
    };
    RpcAction::Reply {
        status,
        body: rpc_error(id, code, message).to_compact_json(),
    }
}

fn count_nodes(value: &JsonValue, limit: usize) -> Option<usize> {
    if limit < 1 {
        return None;
    }
    let mut count = 1usize;
    match value {
        JsonValue::Array(items) => {
            for item in items {
                count += count_nodes(item, limit - count)?;
            }
        }
        JsonValue::Object(fields) => {
            for (_, item) in fields {
                count += count_nodes(item, limit - count)?;
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) => {}
    }
    Some(count)
}

fn bounded_nodes(body: &JsonValue) -> Option<usize> {
    let env_limit = MO_LIMIT_MCP_ENVELOPE_NODES as usize;
    let pay_limit = MO_LIMIT_MCP_PAYLOAD_NODES as usize;
    let Some(fields) = body.as_object() else {
        return count_nodes(body, env_limit);
    };
    if find_json_field(fields, "method").and_then(JsonValue::as_str) != Some("tools/call") {
        return count_nodes(body, env_limit);
    }
    let mut envelope = 1usize;
    for (key, value) in fields {
        if key == "params" {
            if let Some(params) = value.as_object() {
                envelope += 1;
                if envelope > env_limit {
                    return None;
                }
                for (name, item) in params {
                    if name == "arguments" {
                        count_nodes(item, pay_limit)?;
                    } else {
                        envelope += count_nodes(item, env_limit - envelope)?;
                    }
                }
            } else {
                envelope += count_nodes(value, env_limit - envelope)?;
            }
        } else {
            envelope += count_nodes(value, env_limit - envelope)?;
        }
    }
    Some(envelope)
}

fn is_valid_rpc_id(id: &JsonValue) -> bool {
    match id {
        JsonValue::String(text) => text.len() <= 128,
        JsonValue::Number(raw) => {
            if raw.len() > 128 || raw.is_empty() {
                return false;
            }
            let bytes = raw.as_bytes();
            let start = usize::from(bytes[0] == b'-');
            let Some(&first) = bytes.get(start) else {
                return false;
            };
            if first == b'0' {
                return bytes.len() == start + 1;
            }
            if !matches!(first, b'1'..=b'9') {
                return false;
            }
            bytes[start + 1..].iter().all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

fn initialized_result(server_version: &str) -> JsonValue {
    JsonValue::Object(vec![
        (
            "protocolVersion".to_string(),
            JsonValue::string("2025-11-25"),
        ),
        (
            "capabilities".to_string(),
            JsonValue::Object(vec![(
                "tools".to_string(),
                JsonValue::Object(vec![("listChanged".to_string(), JsonValue::Bool(true))]),
            )]),
        ),
        (
            "serverInfo".to_string(),
            JsonValue::Object(vec![
                ("name".to_string(), JsonValue::string("mo")),
                ("version".to_string(), JsonValue::string(server_version)),
            ]),
        ),
    ])
}

#[must_use]
pub fn receive_request(
    text: &str,
    version: Option<&str>,
    catalog: &PreparedCatalog,
    server_version: &str,
    admin: bool,
) -> RpcAction {
    let Some(body) = parse_json_strict(text, MAX_MCP_JSON_DEPTH) else {
        return protocol_error(None, -32700, "Parse error");
    };
    if bounded_nodes(&body).is_none() {
        return RpcAction::Reply {
            status: 413,
            body: String::new(),
        };
    }
    let Some(fields) = body.as_object() else {
        let msg = if matches!(body, JsonValue::Array(_)) {
            "Invalid Request: batches are not supported"
        } else {
            "Invalid Request"
        };
        return protocol_error(None, -32600, msg);
    };
    if find_json_field(fields, "method").and_then(JsonValue::as_str) != Some("initialize")
        && version != Some("2025-11-25")
    {
        return RpcAction::Reply {
            status: 400,
            body: JsonValue::Object(vec![
                ("jsonrpc".to_string(), JsonValue::string("2.0")),
                (
                    "error".to_string(),
                    JsonValue::Object(vec![
                        ("code".to_string(), JsonValue::int(-32600)),
                        (
                            "message".to_string(),
                            JsonValue::string(
                                "Unsupported protocol version: send MCP-Protocol-Version: 2025-11-25",
                            ),
                        ),
                        (
                            "data".to_string(),
                            JsonValue::Object(vec![(
                                "supported".to_string(),
                                JsonValue::Array(vec![JsonValue::string("2025-11-25")]),
                            )]),
                        ),
                    ]),
                ),
            ])
            .to_compact_json(),
        };
    }
    if find_json_field(fields, "jsonrpc").and_then(JsonValue::as_str) != Some("2.0") {
        return protocol_error(None, -32600, "Invalid Request");
    }
    let method_name = match find_json_field(fields, "method") {
        Some(JsonValue::String(s)) => s.clone(),
        Some(_) => return protocol_error(None, -32600, "Invalid Request"),
        None => {
            if find_json_field(fields, "result").is_some()
                || find_json_field(fields, "error").is_some()
            {
                return RpcAction::Reply {
                    status: 400,
                    body: String::new(),
                };
            }
            return protocol_error(None, -32600, "Invalid Request");
        }
    };
    if find_json_field(fields, "result").is_some() || find_json_field(fields, "error").is_some() {
        return protocol_error(None, -32600, "Invalid Request");
    }
    let params = match find_json_field(fields, "params") {
        None => JsonValue::Object(Vec::new()),
        Some(v @ (JsonValue::Object(_) | JsonValue::Array(_))) => v.clone(),
        Some(_) => return protocol_error(None, -32600, "Invalid Request"),
    };
    let Some(id) = find_json_field(fields, "id").cloned() else {
        return RpcAction::Reply {
            status: 202,
            body: String::new(),
        };
    };
    if !is_valid_rpc_id(&id) {
        return protocol_error(None, -32600, "Invalid Request");
    }
    let id_text = id.to_compact_json();
    let request = RpcRequest {
        id: id.clone(),
        id_text,
        method: method_name.clone(),
        params,
    };

    if !matches!(
        method_name.as_str(),
        "initialize" | "ping" | "tools/list" | "tools/call"
    ) {
        return protocol_error(Some(id), -32601, "Method not found");
    }
    let Some(pfields) = request.params.as_object() else {
        return protocol_error(Some(id), -32602, "Invalid params: params must be an object");
    };
    if let Some(meta) = find_json_field(pfields, "_meta")
        && meta.as_object().is_none()
    {
        return protocol_error(Some(id), -32602, "Invalid params: params must be an object");
    }

    match method_name.as_str() {
        "initialize" => {
            let ok = find_json_field(pfields, "protocolVersion")
                .and_then(JsonValue::as_str)
                .is_some()
                && find_json_field(pfields, "capabilities")
                    .and_then(JsonValue::as_object)
                    .is_some()
                && find_json_field(pfields, "clientInfo")
                    .and_then(JsonValue::as_object)
                    .is_some_and(|info| {
                        find_json_field(info, "name")
                            .and_then(JsonValue::as_str)
                            .is_some()
                            && find_json_field(info, "version")
                                .and_then(JsonValue::as_str)
                                .is_some()
                    });
            if !ok {
                return protocol_error(
                    Some(id),
                    -32602,
                    "Invalid params: initialize needs protocolVersion, capabilities and clientInfo",
                );
            }
            RpcAction::Session {
                body: rpc_result(id, initialized_result(server_version)).to_compact_json(),
            }
        }
        "ping" => RpcAction::Reply {
            status: 200,
            body: rpc_result(id, JsonValue::Object(Vec::new())).to_compact_json(),
        },
        "tools/list" => {
            let start = match find_json_field(pfields, "cursor") {
                None => 0usize,
                Some(JsonValue::String(cursor)) => {
                    let mut parts = cursor.split('.');
                    let (Some(spelling), Some(key), None) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        return protocol_error(Some(id), -32602, "Invalid params: invalid cursor");
                    };
                    if key != catalog.image_key {
                        return protocol_error(Some(id), -32602, "Invalid params: invalid cursor");
                    }
                    let Ok(index) = spelling.parse::<usize>() else {
                        return protocol_error(Some(id), -32602, "Invalid params: invalid cursor");
                    };
                    let limit = if admin {
                        VIEW_NAMES.len()
                    } else {
                        catalog.tool_names.len()
                    };
                    if index >= limit || index.to_string() != spelling {
                        return protocol_error(Some(id), -32602, "Invalid params: invalid cursor");
                    }
                    index
                }
                Some(_) => {
                    return protocol_error(Some(id), -32602, "Invalid params: invalid cursor");
                }
            };
            match catalog.page(start, &id) {
                Some(val) => RpcAction::Reply {
                    status: 200,
                    body: val.to_compact_json(),
                },
                None => protocol_error(Some(id), -32603, "Internal error"),
            }
        }
        "tools/call" => {
            let Some(tool_name) = find_json_field(pfields, "name").and_then(JsonValue::as_str)
            else {
                return protocol_error(Some(id), -32602, "Invalid params: name must be a string");
            };
            let arguments = match find_json_field(pfields, "arguments") {
                None => JsonValue::Object(Vec::new()),
                Some(v @ JsonValue::Object(_)) => v.clone(),
                Some(_) => {
                    return protocol_error(
                        Some(id),
                        -32602,
                        "Invalid params: arguments must be an object",
                    );
                }
            };
            if !admin {
                if let Some(pos) = catalog.tool_names.iter().position(|n| n == tool_name) {
                    return RpcAction::Call {
                        request,
                        tool: pos,
                        arguments,
                    };
                }
                return protocol_error(Some(id), -32602, "Invalid params: unknown tool");
            }
            if let Some(pos) = VIEW_NAMES.iter().position(|&n| n == tool_name) {
                if valid_view_args(pos, &arguments) {
                    let offset = view_offset(&arguments);
                    return RpcAction::Operator {
                        request,
                        view: pos,
                        arguments,
                        offset,
                    };
                }
                return protocol_error(Some(id), -32602, "Invalid params: invalid view arguments");
            }
            protocol_error(Some(id), -32602, "Invalid params: unknown tool")
        }
        _ => protocol_error(Some(id), -32601, "Method not found"),
    }
}

fn rendered_tool_result(content: JsonValue, text: &str, failed: bool) -> JsonValue {
    JsonValue::Object(vec![
        (
            "content".to_string(),
            JsonValue::Array(vec![JsonValue::Object(vec![
                ("type".to_string(), JsonValue::string("text")),
                ("text".to_string(), JsonValue::string(text)),
            ])]),
        ),
        ("structuredContent".to_string(), content),
        ("isError".to_string(), JsonValue::Bool(failed)),
    ])
}

fn bounded_tool_reply(
    id: JsonValue,
    content: JsonValue,
    failed: bool,
    byte_limit: usize,
) -> Option<String> {
    let text = content.to_compact_json();
    if text.len() > byte_limit / 2 {
        return None;
    }
    let body = rpc_result(id, rendered_tool_result(content, &text, failed)).to_compact_json();
    (body.len() <= byte_limit).then_some(body)
}

#[must_use]
pub fn tool_reply_json(
    id: JsonValue,
    value: JsonValue,
    failed: bool,
    byte_limit: usize,
) -> Option<String> {
    let content = if failed {
        JsonValue::Object(vec![(
            "error".to_string(),
            JsonValue::Object(vec![
                ("kind".to_string(), JsonValue::string("application")),
                ("value".to_string(), value),
            ]),
        )])
    } else {
        JsonValue::Object(vec![("value".to_string(), value)])
    };
    bounded_tool_reply(id, content, failed, byte_limit)
}

#[must_use]
pub fn operator_reply_json(
    id: JsonValue,
    value: JsonValue,
    refused: bool,
    byte_limit: usize,
) -> Option<String> {
    let content = JsonValue::Object(vec![("value".to_string(), value)]);
    bounded_tool_reply(id, content, refused, byte_limit)
}

#[must_use]
pub fn upgrade_reply_json(
    id: JsonValue,
    report_json: &str,
    text: &str,
    refused: bool,
    byte_limit: usize,
) -> Option<String> {
    let content = parse_json_strict(report_json, MAX_MCP_JSON_DEPTH)?;
    if report_json.len() + text.len() > byte_limit / 2 {
        return None;
    }
    let body = rpc_result(id, rendered_tool_result(content, text, refused)).to_compact_json();
    (body.len() <= byte_limit).then_some(body)
}

#[must_use]
pub fn runtime_error_reply_json(id_raw_json: &str, code: &str, effect: &str) -> String {
    let message = match code {
        "invalid_arguments" => "the arguments do not match the tool's input schema",
        "busy" => "service mailbox is full; retry later",
        "stopped" => "the service is stopped",
        "memory_limit" => "the call ran out of memory; service state is unchanged",
        "work_limit" => "the call ran out of instructions; service state is unchanged",
        "handler_failed" => "the tool handler failed; service state is unchanged",
        "store_failed" => "saving service state failed; whether this call took effect is unknown",
        "rate_limited" => "too many calls; retry later",
        "response_limit" => "the tool result is larger than the response limit",
        "removed_by_upgrade" => {
            "an upgrade removed this tool or changed its arguments; this call had no effect"
        }
        _ => "internal error in the Mo runtime",
    };
    let content = JsonValue::Object(vec![(
        "error".to_string(),
        JsonValue::Object(vec![
            ("kind".to_string(), JsonValue::string("runtime")),
            ("code".to_string(), JsonValue::string(code)),
            ("message".to_string(), JsonValue::string(message)),
            ("effect".to_string(), JsonValue::string(effect)),
        ]),
    )]);
    let text = content.to_compact_json();
    let result_json = rendered_tool_result(content, &text, true).to_compact_json();
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id_raw_json},\"result\":{result_json}}}")
}

fn parse_client_envelope(wire: &str) -> Option<Vec<(String, JsonValue)>> {
    let (head, body) = wire.split_once("\r\n\r\n")?;
    if head.len() + 4 > 1024 || body.len() > 32_768 {
        return None;
    }
    let mut lines = head.split("\r\n");
    let status = lines.next()?;
    if status != "HTTP/1.1 200 OK" && status != "HTTP/1.0 200 OK" {
        return None;
    }
    let mut length: Option<usize> = None;
    let mut content_type = false;
    for line in lines {
        if line.bytes().any(|c| (c < 32 && c != b'\t') || c == 127) {
            return None;
        }
        let (raw_name, raw_val) = line.split_once(':')?;
        let name = raw_name.to_ascii_lowercase();
        let value = raw_val.trim();
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return None;
        }
        if name == "content-length" {
            if length.is_some() {
                return None;
            }
            let parsed = value.parse::<usize>().ok()?;
            if parsed.to_string() != value {
                return None;
            }
            length = Some(parsed);
        } else if name == "transfer-encoding" {
            return None;
        } else if name == "content-type" {
            if content_type || value != "application/json" {
                return None;
            }
            content_type = true;
        }
    }
    if length != Some(body.len()) || !content_type {
        return None;
    }
    let env = parse_json_strict(body, MAX_MCP_JSON_DEPTH)?;
    let env_fields = env.as_object()?;
    if find_json_field(env_fields, "jsonrpc").and_then(JsonValue::as_str) != Some("2.0") {
        return None;
    }
    if find_json_field(env_fields, "id").and_then(JsonValue::as_whole_i64) != Some(1) {
        return None;
    }
    if find_json_field(env_fields, "error").is_some() {
        return None;
    }
    match find_json_field(env_fields, "result")? {
        JsonValue::Object(entries) => Some(entries.clone()),
        _ => None,
    }
}

fn is_rate_limited_content(structured: &JsonValue) -> bool {
    let Some(err) = structured.get("error") else {
        return false;
    };
    err.get("kind").and_then(JsonValue::as_str) == Some("runtime")
        && err.get("code").and_then(JsonValue::as_str) == Some("rate_limited")
        && err.get("effect").and_then(JsonValue::as_str) == Some("none")
}

fn field_to_text(value: &JsonValue, key: &str) -> Option<String> {
    match value.get(key)? {
        JsonValue::String(s) => Some(s.clone()),
        JsonValue::Number(n) => Some(n.clone()),
        JsonValue::Null => Some(String::new()),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct ClientFetchPage {
    pub export: String,
    pub sequence: String,
    pub encoded_sequence: String,
    pub offset: String,
    pub length: String,
    pub total: String,
    pub pages: String,
    pub checksum: String,
    pub digest: String,
    pub base64: String,
}

#[derive(Debug, Clone)]
pub enum ClientFetchWire {
    RateLimited,
    Error(String),
    Page(Box<ClientFetchPage>),
}

#[must_use]
pub fn parse_fetch_page_wire(wire: &str) -> Option<ClientFetchWire> {
    let fields = parse_client_envelope(wire)?;
    let structured = find_json_field(&fields, "structuredContent")?;
    if find_json_field(&fields, "isError") == Some(&JsonValue::Bool(true)) {
        if is_rate_limited_content(structured) {
            return Some(ClientFetchWire::RateLimited);
        }
        let page = structured.get("value")?;
        let err = field_to_text(page, "error")?;
        if err == "export_replaced" || err == "export_released" {
            return Some(ClientFetchWire::Error(err));
        }
        return None;
    }
    if find_json_field(&fields, "isError") != Some(&JsonValue::Bool(false)) {
        return None;
    }
    let page = structured.get("value")?;
    let page_fields = page.as_object()?;
    let kind = find_json_field(page_fields, "kind").and_then(JsonValue::as_str)?;
    if kind != "state" && kind != "failure" {
        return None;
    }
    if find_json_field(page_fields, "version").and_then(JsonValue::as_whole_i64) != Some(1) {
        return None;
    }
    for key in [
        "export",
        "sequence",
        "encoded_sequence",
        "checksum",
        "base64",
    ] {
        find_json_field(page_fields, key).and_then(JsonValue::as_str)?;
    }
    for key in ["offset", "length", "total", "pages"] {
        if !matches!(
            find_json_field(page_fields, key),
            Some(JsonValue::Number(_))
        ) {
            return None;
        }
    }
    match find_json_field(page_fields, "digest") {
        Some(JsonValue::Null | JsonValue::String(_)) => {}
        _ => return None,
    }
    let offset = field_to_text(page, "offset")?.parse::<i64>().ok()?;
    let size = field_to_text(page, "length")?.parse::<i64>().ok()?;
    let total = field_to_text(page, "total")?.parse::<i64>().ok()?;
    if offset < 0 || size < 0 || total < 0 {
        return None;
    }
    let next = find_json_field(page_fields, "next")?;
    let export_id = field_to_text(page, "export")?;
    if offset.checked_add(size) == Some(total) {
        if next != &JsonValue::Null {
            return None;
        }
    } else {
        if find_json_field(page_fields, "digest") != Some(&JsonValue::Null) {
            return None;
        }
        let mut expected = vec![
            ("kind".to_string(), JsonValue::string(kind)),
            ("export".to_string(), JsonValue::String(export_id.clone())),
            ("offset".to_string(), JsonValue::int(offset + size)),
        ];
        if kind == "failure" {
            let fid = field_to_text(page, "failure")?.parse::<i64>().ok()?;
            if fid <= 0 {
                return None;
            }
            expected.push(("failure".to_string(), JsonValue::int(fid)));
        }
        if !next.equal_unordered(&JsonValue::Object(expected)) {
            return None;
        }
    }
    Some(ClientFetchWire::Page(Box::new(ClientFetchPage {
        export: export_id,
        sequence: field_to_text(page, "sequence")?,
        encoded_sequence: field_to_text(page, "encoded_sequence")?,
        offset: field_to_text(page, "offset")?,
        length: field_to_text(page, "length")?,
        total: field_to_text(page, "total")?,
        pages: field_to_text(page, "pages")?,
        checksum: field_to_text(page, "checksum")?,
        digest: field_to_text(page, "digest")?,
        base64: field_to_text(page, "base64")?,
    })))
}

#[derive(Debug, Clone)]
pub enum ClientUpgradeWire {
    RateLimited,
    Reply {
        failed: bool,
        text: String,
        json: String,
        slot: String,
    },
}

#[must_use]
pub fn parse_upgrade_wire(wire: &str) -> Option<ClientUpgradeWire> {
    let fields = parse_client_envelope(wire)?;
    let failed = find_json_field(&fields, "isError")?.as_bool()?;
    let structured = find_json_field(&fields, "structuredContent")?;
    if failed && is_rate_limited_content(structured) {
        return Some(ClientUpgradeWire::RateLimited);
    }
    structured.as_object()?;
    let items = find_json_field(&fields, "content")?.as_array()?;
    let first = items.first()?;
    let rendered = field_to_text(first, "text")?;
    let slot = field_to_text(structured, "slot").unwrap_or_default();
    Some(ClientUpgradeWire::Reply {
        failed,
        text: rendered,
        json: structured.to_compact_json(),
        slot,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientOverviewSource {
    RateLimited,
    None,
    Digest(String),
}

#[must_use]
pub fn parse_overview_source_wire(wire: &str) -> Option<ClientOverviewSource> {
    let fields = parse_client_envelope(wire)?;
    let structured = find_json_field(&fields, "structuredContent")?;
    if find_json_field(&fields, "isError") == Some(&JsonValue::Bool(true)) {
        return is_rate_limited_content(structured).then_some(ClientOverviewSource::RateLimited);
    }
    if find_json_field(&fields, "isError") != Some(&JsonValue::Bool(false)) {
        return None;
    }
    let val = structured.get("value")?;
    match val.get("program_source")? {
        JsonValue::String(s) => Some(ClientOverviewSource::Digest(s.clone())),
        JsonValue::Null => Some(ClientOverviewSource::None),
        _ => None,
    }
}
