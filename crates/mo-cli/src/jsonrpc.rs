//! JSON-RPC 2.0 helpers shared by the stdio MCP servers (`mo mcp`, `mo rewind --mcp`) and `mo lsp`.

use std::io::{BufRead, Write};

use mo_service::binary::push_json_string;
use mo_service::{JsonValue, find_json_field, parse_json};

pub(crate) fn result(id: &str, result_json: &str) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result_json}}}")
}

pub(crate) fn error(id: &str, code: i64, message: &str) -> String {
    let mut out =
        format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":{code},\"message\":");
    push_json_string(&mut out, message);
    out.push_str("}}");
    out
}

pub(crate) fn id_string(id: Option<&JsonValue>) -> String {
    match id {
        Some(JsonValue::Number(n)) => n.clone(),
        Some(JsonValue::String(s)) => {
            let mut out = String::new();
            push_json_string(&mut out, s);
            out
        }
        _ => "null".to_string(),
    }
}

pub(crate) fn field<'a>(value: Option<&'a JsonValue>, key: &str) -> Option<&'a JsonValue> {
    match value {
        Some(JsonValue::Object(entries)) => find_json_field(entries, key),
        _ => None,
    }
}

pub(crate) fn arg_u64(args: Option<&JsonValue>, key: &str) -> Option<u64> {
    match field(args, key) {
        Some(JsonValue::Number(n)) => n.parse().ok(),
        _ => None,
    }
}

pub(crate) fn arg_string(args: Option<&JsonValue>, key: &str) -> Option<String> {
    match field(args, key) {
        Some(JsonValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn text_result(id: &str, payload: &str, is_error: bool) -> String {
    let mut out = String::from("{\"content\":[{\"type\":\"text\",\"text\":");
    push_json_string(&mut out, payload);
    out.push_str("}],\"isError\":");
    out.push_str(if is_error { "true" } else { "false" });
    out.push('}');
    result(id, &out)
}

/// Runs one MCP tool by name; returns its text and whether that text is an error.
pub(crate) type ToolCall<'a> = dyn FnMut(&str, Option<&JsonValue>) -> (String, bool) + 'a;

/// Serves newline-delimited MCP over stdin until it closes. `call` runs one tool and returns its
/// text payload and whether it is an error.
pub(crate) fn serve_mcp(
    server_name: &str,
    instructions: Option<&str>,
    tools_list: &str,
    call: &mut ToolCall<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            let _ = writeln!(errors, "{server_name}: stdin read failed");
            return 1;
        };
        if line.trim().is_empty() {
            continue;
        }
        let parsed = parse_json(&line);
        let request = parsed.as_ref();
        let id = id_string(field(request, "id"));
        let is_notification = field(request, "id").is_none();
        let reply = match (request, field(request, "method")) {
            (None, _) => Some(error("null", -32700, "parse error")),
            (Some(JsonValue::Object(_)), Some(JsonValue::String(method))) => {
                match method.as_str() {
                    "initialize" => {
                        let mut body = format!(
                            "{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"{server_name}\",\"version\":\"{}\"}}",
                            crate::identity::MO_VERSION
                        );
                        if let Some(text) = instructions {
                            body.push_str(",\"instructions\":");
                            push_json_string(&mut body, text);
                        }
                        body.push('}');
                        Some(result(&id, &body))
                    }
                    "ping" => Some(result(&id, "{}")),
                    "tools/list" => Some(result(&id, tools_list)),
                    "tools/call" => {
                        let params = field(request, "params");
                        let name = arg_string(params, "name").unwrap_or_default();
                        let (payload, is_error) = call(&name, field(params, "arguments"));
                        Some(text_result(&id, &payload, is_error))
                    }
                    _ if is_notification => None,
                    _ => Some(error(&id, -32601, "method not found")),
                }
            }
            _ => Some(error(&id, -32600, "invalid request")),
        };
        if let Some(reply) = reply
            && (!is_notification || !matches!(request, Some(JsonValue::Object(_))))
        {
            let _ = writeln!(output, "{reply}");
            let _ = output.flush();
        }
    }
    0
}
