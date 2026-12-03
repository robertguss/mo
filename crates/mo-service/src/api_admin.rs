//! Unified `api` control plane: live telemetry, mode-`0600` `--admin-socket`,
//! opt-in `/__mo` developer inspector, and `mo push` hot-reload with actor state preservation.

use std::collections::BTreeMap;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mo_def::limits::{MO_LIMIT_MCP_BODY_BYTES, MO_LIMIT_MCP_CONNECTIONS, MO_SOURCE_STACK_SIZE};
use mo_vm::ActorInspectInfo;

use crate::api_server::WorkerPool;
use crate::binary::push_json_string;
use crate::sse_broker::{JsonValue, find_json_field, parse_json};

#[derive(Default)]
pub(crate) struct RouteTelemetry {
    pub(crate) count: u64,
    pub(crate) errors: u64,
    pub(crate) total_us: u64,
    pub(crate) max_us: u64,
}

pub(crate) struct ApiTelemetry {
    pub(crate) started_at: Instant,
    pub(crate) total_requests: u64,
    pub(crate) total_errors: u64,
    pub(crate) routes: BTreeMap<String, RouteTelemetry>,
}

impl ApiTelemetry {
    pub(crate) fn new() -> Self {
        Self {
            started_at: Instant::now(),
            total_requests: 0,
            total_errors: 0,
            routes: BTreeMap::new(),
        }
    }

    pub(crate) fn record(&mut self, method: &str, path: &str, status: i32, elapsed_us: u64) {
        self.total_requests = self.total_requests.saturating_add(1);
        let is_err = status >= 500;
        if is_err {
            self.total_errors = self.total_errors.saturating_add(1);
        }
        let key = format!("{method} {path}");
        if self.routes.len() < 256 || self.routes.contains_key(&key) {
            let entry = self.routes.entry(key).or_default();
            entry.count = entry.count.saturating_add(1);
            if is_err {
                entry.errors = entry.errors.saturating_add(1);
            }
            entry.total_us = entry.total_us.saturating_add(elapsed_us);
            if elapsed_us > entry.max_us {
                entry.max_us = elapsed_us;
            }
        }
    }
}

fn push_actor_json(out: &mut String, a: &ActorInspectInfo) {
    out.push_str("{\"name\":");
    push_json_string(out, &a.name);
    out.push_str(&format!(
        ",\"descriptor\":{},\"durable\":{},\"running\":{},\"call_count\":{},\"state\":",
        a.descriptor, a.durable, a.running, a.call_count
    ));
    push_json_string(out, &a.state_summary);
    out.push_str(",\"moldable\":");
    match &a.moldable_json {
        Some(raw) => out.push_str(raw),
        None => out.push_str("null"),
    }
    out.push('}');
}

#[cfg(unix)]
fn collect_all_actors(pool: &WorkerPool) -> Vec<ActorInspectInfo> {
    let generation = pool.current_gen();
    let mut list: Vec<ActorInspectInfo> = generation
        .durable_actors
        .values()
        .map(|h| h.inspect())
        .collect();
    if let Some(ref rt) = generation.actors {
        list.extend(rt.inspect_actors());
    }
    list.sort_by_key(|a| a.descriptor);
    list
}

#[cfg(unix)]
pub(crate) fn actors_json(pool: &WorkerPool, filter: Option<&str>) -> Option<String> {
    let generation = pool.current_gen();
    let list = collect_all_actors(pool);
    if let Some(target) = filter {
        let matched_durable = generation
            .durable_actors
            .values()
            .find(|h| h.matches_selector(target))
            .map(|h| h.descriptor());
        let found = list
            .iter()
            .find(|a| a.name == target || Some(a.descriptor) == matched_durable)?;
        let mut out = String::new();
        push_actor_json(&mut out, found);
        return Some(out);
    }
    let mut out = String::from("{\"actors\":[");
    for (i, a) in list.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_actor_json(&mut out, a);
    }
    out.push_str("]}");
    Some(out)
}

#[cfg(unix)]
pub(crate) fn traces_json(pool: &WorkerPool) -> String {
    let ring = pool
        .recent_traces
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out = String::from("{\"traces\":[");
    for (i, t) in ring.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"id\":{},\"timestamp_us\":{},\"method\":",
            t.id, t.timestamp_us
        ));
        push_json_string(&mut out, &t.method);
        out.push_str(",\"path\":");
        push_json_string(&mut out, &t.path);
        out.push_str(&format!(",\"status\":{},\"reason\":", t.status));
        push_json_string(&mut out, &t.reason);
        out.push_str(&format!(",\"bytes\":{}}}", t.trace_bytes.len()));
    }
    out.push_str("]}");
    out
}

#[cfg(unix)]
pub(crate) fn trace_bytes(pool: &WorkerPool, id: u64) -> Option<Vec<u8>> {
    let ring = pool
        .recent_traces
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ring.iter()
        .find(|t| t.id == id)
        .map(|t| t.trace_bytes.clone())
}

#[cfg(unix)]
pub(crate) fn status_json(pool: &WorkerPool) -> String {
    let generation = pool.current_gen();
    let durable_count = generation.durable_actors.len();
    let actors = collect_all_actors(pool);
    let parked = pool.parked_keepalive_count();
    let sse_clients = pool.sse_client_count();
    let ws_clients = pool.ws_client_count();
    let telem = pool
        .telemetry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let uptime_ms = telem.started_at.elapsed().as_millis() as u64;
    let mut out = format!(
        "{{\"mode\":\"api\",\"generation\":{},\"durable_actors\":{durable_count}",
        generation.id
    );
    out.push_str(",\"bind\":");
    push_json_string(&mut out, &pool.bound_bind);
    out.push_str(&format!(
        ",\"port\":{},\"uptime_ms\":{},\"total_requests\":{},\"total_errors\":{},\"parked_keepalive\":{},\"sse_clients\":{},\"ws_clients\":{},\"routes\":[",
        pool.bound_port,
        uptime_ms,
        telem.total_requests,
        telem.total_errors,
        parked,
        sse_clients,
        ws_clients
    ));
    for (i, (route, stats)) in telem.routes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let avg_us = stats.total_us.checked_div(stats.count).unwrap_or(0);
        out.push_str("{\"route\":");
        push_json_string(&mut out, route);
        out.push_str(&format!(
            ",\"count\":{},\"errors\":{},\"avg_us\":{},\"max_us\":{}}}",
            stats.count, stats.errors, avg_us, stats.max_us
        ));
    }
    drop(telem);
    out.push_str("],\"actors\":[");
    for (i, a) in actors.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_actor_json(&mut out, a);
    }
    out.push_str("],\"recent_traces\":");
    let ring = pool
        .recent_traces
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    out.push('[');
    for (i, t) in ring.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"id\":{},\"timestamp_us\":{},\"method\":",
            t.id, t.timestamp_us
        ));
        push_json_string(&mut out, &t.method);
        out.push_str(",\"path\":");
        push_json_string(&mut out, &t.path);
        out.push_str(&format!(",\"status\":{},\"reason\":", t.status));
        push_json_string(&mut out, &t.reason);
        out.push_str(&format!(",\"bytes\":{}}}", t.trace_bytes.len()));
    }
    out.push_str("]}");
    out
}

const INSPECTOR_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Mo Inspector</title>
<style>body{font:14px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace;margin:24px;background:#0e1116;color:#e6edf3}
h1,h2{color:#79c0ff}table{border-collapse:collapse;width:100%;margin:12px 0}th,td{border:1px solid #30363d;padding:6px 10px;text-align:left}
a{color:#58a6ff}pre{background:#161b22;padding:12px;border-radius:6px;overflow:auto}</style></head>
<body><h1>Mo Living Inspector (/__mo)</h1><div id="root">Loading…</div>
<script>
const esc = s => String(s)
  .replace(/&/g,'&amp;')
  .replace(/</g,'&lt;')
  .replace(/>/g,'&gt;')
  .replace(/"/g,'&quot;')
  .replace(/'/g,'&#39;');
async function refresh(){
  const s = await (await fetch('/__mo/status.json')).json();
  let h = `<p>gen ${esc(s.generation)} | ${esc(s.bind)}:${esc(s.port)} | uptime ${esc(s.uptime_ms)}ms | reqs ${esc(s.total_requests)} | errs ${esc(s.total_errors)}</p>`;
  h += '<h2>Routes</h2><table><tr><th>Route</th><th>Count</th><th>Errors</th><th>Avg us</th><th>Max us</th></tr>';
  for(const r of s.routes){ h += `<tr><td>${esc(r.route)}</td><td>${esc(r.count)}</td><td>${esc(r.errors)}</td><td>${esc(r.avg_us)}</td><td>${esc(r.max_us)}</td></tr>`; }
  h += '</table><h2>Actors</h2>';
  for(const a of s.actors){ h += `<h3>${esc(a.name)} (${a.durable?'durable':'memory'}, calls=${esc(a.call_count)})</h3><pre>${esc(JSON.stringify(a.moldable||a.state,null,2))}</pre>`; }
  h += '<h2>Recent Failure Traces</h2><table><tr><th>ID</th><th>Method</th><th>Path</th><th>Status</th><th>Reason</th><th>Download</th></tr>';
  for(const t of s.recent_traces){ h += `<tr><td>${esc(t.id)}</td><td>${esc(t.method)}</td><td>${esc(t.path)}</td><td>${esc(t.status)}</td><td>${esc(t.reason)}</td><td><a href="/__mo/traces/${esc(t.id)}.motrace">.motrace</a></td></tr>`; }
  h += '</table>';
  document.getElementById('root').innerHTML = h;
}
refresh(); setInterval(refresh, 2000);
</script></body></html>"#;

fn is_loopback_host_header(headers: &[(String, String)]) -> bool {
    let mut hosts = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.trim());
    let Some(raw) = hosts.next() else {
        return false;
    };
    if hosts.next().is_some() || raw.is_empty() {
        return false;
    }
    let host_only = if let Some(after_open) = raw.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return false;
        };
        let suffix = &after_open[close + 1..];
        if !suffix.is_empty()
            && (!suffix.starts_with(':')
                || suffix[1..].is_empty()
                || !suffix[1..].bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        &after_open[..close]
    } else if raw.matches(':').count() == 1
        && let Some((h, port)) = raw.split_once(':')
    {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        raw
    };
    host_only.eq_ignore_ascii_case("localhost")
        || host_only
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn write_http_response(
    stream: &mut dyn Write,
    status: u16,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> bool {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let csp = if content_type.starts_with("text/html") {
        "Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{csp}Connection: {conn}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).is_ok()
        && stream.write_all(body).is_ok()
        && stream.flush().is_ok()
}

#[cfg(unix)]
pub(crate) fn try_serve_dev_inspector(
    pool: &WorkerPool,
    method: &str,
    req_path: &str,
    req_headers: &[(String, String)],
    keep_alive: bool,
    stream: &mut crate::client_stream::ClientStream,
) -> Option<(i32, bool)> {
    if !pool.inspector_enabled {
        return None;
    }
    if req_path != "/__mo" && !req_path.starts_with("/__mo/") {
        return None;
    }
    let peer_loopback = stream.peer_addr().is_ok_and(|a| a.ip().is_loopback());
    if !peer_loopback || !is_loopback_host_header(req_headers) {
        let ok = write_http_response(
            stream,
            403,
            "application/json",
            b"{\"error\":\"forbidden\"}",
            false,
        );
        return Some((403, ok));
    }
    if !method.eq_ignore_ascii_case("GET") {
        let ok = write_http_response(
            stream,
            405,
            "application/json",
            b"{\"error\":\"method_not_allowed\"}",
            keep_alive,
        );
        return Some((405, ok));
    }
    if req_path == "/__mo" || req_path == "/__mo/" {
        let ok = write_http_response(
            stream,
            200,
            "text/html; charset=utf-8",
            INSPECTOR_HTML.as_bytes(),
            keep_alive,
        );
        return Some((200, ok));
    }
    if req_path == "/__mo/status.json" {
        let body = status_json(pool);
        let ok = write_http_response(stream, 200, "application/json", body.as_bytes(), keep_alive);
        return Some((200, ok));
    }
    if req_path == "/__mo/actors.json" {
        let body = actors_json(pool, None).unwrap_or_else(|| "{\"actors\":[]}".to_string());
        let ok = write_http_response(stream, 200, "application/json", body.as_bytes(), keep_alive);
        return Some((200, ok));
    }
    if req_path == "/__mo/traces.json" {
        let body = traces_json(pool);
        let ok = write_http_response(stream, 200, "application/json", body.as_bytes(), keep_alive);
        return Some((200, ok));
    }
    if let Some(rest) = req_path.strip_prefix("/__mo/traces/")
        && let Some(id_str) = rest.strip_suffix(".motrace")
        && let Ok(id) = id_str.parse::<u64>()
        && let Some(bytes) = trace_bytes(pool, id)
    {
        if let Some(redacted) = mo_host::trace::redact_http_trace_bytes(&bytes) {
            let ok = write_http_response(
                stream,
                200,
                "application/octet-stream",
                &redacted,
                keep_alive,
            );
            return Some((200, ok));
        }
        let ok = write_http_response(
            stream,
            500,
            "application/json",
            b"{\"error\":\"internal_server_error\"}",
            keep_alive,
        );
        return Some((500, ok));
    }
    let ok = write_http_response(
        stream,
        404,
        "application/json",
        b"{\"error\":\"not_found\"}",
        keep_alive,
    );
    Some((404, ok))
}

#[cfg(unix)]
type AdminRequest = (String, String, Vec<(String, String)>, Vec<u8>);

#[cfg(unix)]
fn read_admin_request(stream: &mut UnixStream) -> Option<AdminRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        if raw.len() > 64 * 1024 {
            return None;
        }
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut content_len = None;
    let mut headers = Vec::new();
    for line in lines {
        let (k, v) = line.split_once(':')?;
        let (k, v) = (k.trim(), v.trim());
        if k.eq_ignore_ascii_case("transfer-encoding") {
            return None;
        }
        if k.eq_ignore_ascii_case("content-length") {
            let len = v.parse::<usize>().ok()?;
            if content_len.replace(len).is_some() || len > MO_LIMIT_MCP_BODY_BYTES as usize {
                return None;
            }
        }
        headers.push((k.to_string(), v.to_string()));
    }
    let content_len = content_len.unwrap_or(0);
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_len);
    Some((method, target, headers, body))
}

#[cfg(unix)]
fn extract_actor_selector<'a>(target: &'a str, headers: &'a [(String, String)]) -> Option<&'a str> {
    if let Some((_, query)) = target.split_once('?') {
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("actor=")
                && !val.is_empty()
            {
                return Some(val);
            }
        }
    }
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-mo-actor"))
        .map(|(_, v)| v.as_str())
        .filter(|s| !s.is_empty())
}

#[cfg(unix)]
fn handle_admin_mcp(
    pool: &WorkerPool,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
    stream: &mut UnixStream,
) {
    let selector = extract_actor_selector(target, headers);
    let generation = pool.current_gen();
    let hosts: Vec<_> = generation.durable_actors.values().cloned().collect();
    if hosts.is_empty() {
        let _ = write_http_response(
            stream,
            404,
            "application/json",
            b"{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32000,\"message\":\"no durable actors running on this api server\"}}",
            false,
        );
        return;
    }
    let host = if let Some(name) = selector {
        let mut matched = hosts.iter().filter(|h| h.matches_selector(name));
        let Some(first) = matched.next() else {
            let _ = write_http_response(
                stream,
                404,
                "application/json",
                b"{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32000,\"message\":\"durable actor not found\"}}",
                false,
            );
            return;
        };
        if matched.next().is_some() {
            let _ = write_http_response(
                stream,
                400,
                "application/json",
                b"{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32602,\"message\":\"ambiguous actor selector; qualify as Module.Actor\"}}",
                false,
            );
            return;
        }
        Arc::clone(first)
    } else if hosts.len() == 1 {
        Arc::clone(&hosts[0])
    } else {
        let names: Vec<&str> = hosts.iter().map(|h| h.actor_name()).collect();
        let msg = format!(
            "multiple durable actors exist ({}); pass --actor NAME or ?actor=NAME",
            names.join(", ")
        );
        let mut out = String::from("{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32602,\"message\":");
        push_json_string(&mut out, &msg);
        out.push_str("}}");
        let _ = write_http_response(stream, 400, "application/json", out.as_bytes(), false);
        return;
    };

    let mut req = format!("{method} /mcp HTTP/1.1\r\nHost: localhost\r\n");
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-type")
            || k.eq_ignore_ascii_case("accept")
            || k.eq_ignore_ascii_case("mcp-protocol-version")
            || k.eq_ignore_ascii_case("mcp-session-id")
        {
            req.push_str(k);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
    }
    if !body.is_empty() || method.eq_ignore_ascii_case("POST") {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    let mut wire = req.into_bytes();
    wire.extend_from_slice(body);

    match host.forward_mcp_http(&wire) {
        Ok(mut bridge) => {
            if method == "GET" {
                let _ = bridge.set_read_timeout(Some(Duration::from_millis(250)));
                let mut buf = [0u8; 4096];
                while !pool.is_stopping() {
                    let mut peer = [rustix::event::PollFd::new(
                        stream,
                        rustix::event::PollFlags::empty(),
                    )];
                    let zero = rustix::event::Timespec {
                        tv_sec: 0,
                        tv_nsec: 0,
                    };
                    if rustix::event::poll(&mut peer, Some(&zero)).is_ok()
                        && peer[0].revents().intersects(
                            rustix::event::PollFlags::HUP | rustix::event::PollFlags::ERR,
                        )
                    {
                        break;
                    }
                    match bridge.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) if stream.write_all(&buf[..n]).is_ok() => {}
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) => {}
                        _ => break,
                    }
                }
            } else {
                let _ = std::io::copy(&mut bridge, stream);
            }
            let _ = stream.flush();
        }
        Err(msg) => {
            let mut out =
                String::from("{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32000,\"message\":");
            push_json_string(&mut out, &msg);
            out.push_str("}}");
            let _ = write_http_response(stream, 503, "application/json", out.as_bytes(), false);
        }
    }
}

#[cfg(unix)]
fn handle_admin_conn(
    pool: &WorkerPool,
    library: Option<&Path>,
    mut stream: UnixStream,
    (method, target, headers, body): AdminRequest,
) {
    let path = target.split('?').next().unwrap_or(&target);
    if path == "/mcp" && matches!(method.as_str(), "POST" | "GET" | "DELETE") {
        handle_admin_mcp(pool, &method, &target, &headers, &body, &mut stream);
        return;
    }
    if method == "GET" && path == "/status" {
        let body = status_json(pool);
        let _ = write_http_response(&mut stream, 200, "application/json", body.as_bytes(), false);
        return;
    }
    if method == "GET" && path == "/actors" {
        let body = actors_json(pool, None).unwrap_or_else(|| "{\"actors\":[]}".to_string());
        let _ = write_http_response(&mut stream, 200, "application/json", body.as_bytes(), false);
        return;
    }
    if method == "GET"
        && let Some(name) = path.strip_prefix("/actors/")
        && !name.is_empty()
    {
        match actors_json(pool, Some(name)) {
            Some(body) => {
                let _ = write_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    body.as_bytes(),
                    false,
                );
            }
            None => {
                let _ = write_http_response(
                    &mut stream,
                    404,
                    "application/json",
                    b"{\"error\":\"actor_not_found\"}",
                    false,
                );
            }
        }
        return;
    }
    if method == "GET" && path == "/traces" {
        let body = traces_json(pool);
        let _ = write_http_response(&mut stream, 200, "application/json", body.as_bytes(), false);
        return;
    }
    if method == "GET"
        && let Some(id_str) = path.strip_prefix("/traces/")
        && let Ok(id) = id_str.parse::<u64>()
    {
        match trace_bytes(pool, id) {
            Some(bytes) => {
                let _ = write_http_response(
                    &mut stream,
                    200,
                    "application/octet-stream",
                    &bytes,
                    false,
                );
            }
            None => {
                let _ = write_http_response(
                    &mut stream,
                    404,
                    "application/json",
                    b"{\"error\":\"trace_not_found\"}",
                    false,
                );
            }
        }
        return;
    }
    if method == "POST" && path == "/reload" {
        let entry = std::str::from_utf8(&body)
            .ok()
            .and_then(parse_json)
            .and_then(|v| match v {
                JsonValue::Object(entries) => match find_json_field(&entries, "entry_file") {
                    Some(JsonValue::String(s)) => Some(s.clone()),
                    _ => None,
                },
                _ => None,
            });
        let Some(entry_str) = entry else {
            let _ = write_http_response(
                &mut stream,
                400,
                "application/json",
                b"{\"ok\":false,\"error\":\"missing entry_file\"}",
                false,
            );
            return;
        };
        match pool.hot_reload(entry_str.as_bytes(), library) {
            Ok((gen_id, preserved)) => {
                let mut out =
                    format!("{{\"ok\":true,\"generation\":{gen_id},\"preserved_actors\":[");
                for (i, name) in preserved.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    push_json_string(&mut out, name);
                }
                out.push_str("]}");
                let _ = write_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    out.as_bytes(),
                    false,
                );
            }
            Err(err) => {
                let mut out = String::from("{\"ok\":false,\"error\":");
                push_json_string(&mut out, &err);
                out.push('}');
                let _ = write_http_response(
                    &mut stream,
                    400,
                    "application/json",
                    out.as_bytes(),
                    false,
                );
            }
        }
        return;
    }
    let _ = write_http_response(
        &mut stream,
        404,
        "application/json",
        b"{\"error\":\"not_found\"}",
        false,
    );
}

#[cfg(unix)]
pub(crate) struct BoundApiAdmin {
    listener: UnixListener,
    path: PathBuf,
}

#[cfg(unix)]
impl BoundApiAdmin {
    pub(crate) fn bind(socket_path: &Path) -> Result<Self, String> {
        let listener = crate::listener::bind_unix_socket(socket_path).map_err(|st| {
            format!(
                "could not bind --admin-socket {}: {}",
                socket_path.display(),
                st.text().unwrap_or("bind failed")
            )
        })?;
        Ok(Self {
            listener,
            path: socket_path.to_path_buf(),
        })
    }

    pub(crate) fn spawn(
        self,
        pool: Arc<WorkerPool>,
        library: Option<PathBuf>,
    ) -> Result<std::thread::JoinHandle<()>, String> {
        std::thread::Builder::new()
            .name("mo-api-admin".to_string())
            .stack_size(MO_SOURCE_STACK_SIZE as usize)
            .spawn(move || self.run(pool, library))
            .map_err(|e| format!("could not spawn api admin thread: {e}"))
    }

    fn run(&self, pool: Arc<WorkerPool>, library: Option<PathBuf>) {
        let mut streams: Vec<std::thread::JoinHandle<()>> = Vec::new();
        while !pool.is_stopping() {
            streams.retain(|worker| !worker.is_finished());
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let Some(req) = read_admin_request(&mut stream) else {
                        continue;
                    };
                    // An SSE subscription must not hold the sole operator request worker.
                    // Keep the mutating requests on that worker, in arrival order.
                    if req.0 == "GET" && req.1.split('?').next() == Some("/mcp") {
                        if streams.len() >= MO_LIMIT_MCP_CONNECTIONS as usize {
                            let _ = write_http_response(
                                &mut stream,
                                503,
                                "application/json",
                                b"{\"error\":\"stream_capacity\"}",
                                false,
                            );
                            continue;
                        }
                        let pool = Arc::clone(&pool);
                        if let Ok(worker) = std::thread::Builder::new()
                            .name("mo-api-admin-sse".into())
                            .stack_size(2 << 20)
                            .spawn(move || handle_admin_conn(&pool, None, stream, req))
                        {
                            streams.push(worker);
                        }
                    } else {
                        handle_admin_conn(&pool, library.as_deref(), stream, req);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break,
            }
        }
        for worker in streams {
            let _ = worker.join();
        }
    }
}

#[cfg(unix)]
impl Drop for BoundApiAdmin {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
fn unix_http_exchange(socket_path: &Path, request: &[u8]) -> Option<(u16, Vec<u8>)> {
    let mut stream = UnixStream::connect(socket_path).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    stream.write_all(request).ok()?;
    stream.flush().ok()?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).ok()?;
    let sep = resp.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&resp[..sep]).ok()?;
    let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, resp[sep + 4..].to_vec()))
}

#[cfg(unix)]
pub(crate) fn try_push_api(
    admin_socket: &Path,
    candidate_path: &[u8],
    json: bool,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Option<i32> {
    let (status, body) = unix_http_exchange(
        admin_socket,
        b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )?;
    if status != 200 {
        return None;
    }
    let parsed_status = std::str::from_utf8(&body).ok().and_then(parse_json);
    let Some(JsonValue::Object(fields)) = parsed_status else {
        return None;
    };
    let is_api = matches!(
        find_json_field(&fields, "mode"),
        Some(JsonValue::String(s)) if s == "api"
    );
    if !is_api {
        return None;
    }
    // Route any api server with durable actor(s) through full mo-upgrade (`MOSB\x01`,
    // `--migrate`, schema adoption, live swap). Keep `/reload` fast-path only when 0 durable actors exist.
    let has_durable = matches!(
        find_json_field(&fields, "durable_actors"),
        Some(JsonValue::Number(n)) if n != "0"
    );
    if has_durable {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    let raw_path = Path::new(std::ffi::OsStr::from_bytes(candidate_path));
    let canonical = std::fs::canonicalize(raw_path).unwrap_or_else(|_| raw_path.to_path_buf());
    let mut payload = String::from("{\"entry_file\":");
    push_json_string(&mut payload, &canonical.to_string_lossy());
    payload.push('}');
    let req = format!(
        "POST /reload HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let Some((reload_status, reload_body)) = unix_http_exchange(admin_socket, req.as_bytes())
    else {
        let _ = writeln!(
            errors,
            "mo push: api server closed admin socket during reload"
        );
        let _ = errors.flush();
        return Some(1);
    };
    let text = String::from_utf8_lossy(&reload_body);
    if reload_status == 200 {
        if json {
            let _ = writeln!(output, "{text}");
        } else {
            let _ = writeln!(output, "mo push: reloaded api generation ({text})");
        }
        let _ = output.flush();
        Some(0)
    } else {
        if json {
            let _ = writeln!(output, "{text}");
            let _ = output.flush();
        } else {
            let _ = writeln!(errors, "mo push: api reload failed: {text}");
            let _ = errors.flush();
        }
        Some(1)
    }
}
