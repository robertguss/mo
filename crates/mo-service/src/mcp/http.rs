use mo_def::limits::{
    MO_LIMIT_MCP_BODY_BYTES, MO_LIMIT_MCP_CHUNKS, MO_LIMIT_MCP_HEADER_BYTES,
    MO_LIMIT_MCP_HEADER_FIELDS, MO_LIMIT_MCP_INGRESS_BYTES, MO_LIMIT_MCP_LINE_BYTES,
    MO_LIMIT_MCP_TRAILER_BYTES, MO_LIMIT_MCP_TRAILER_FIELDS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub size: usize,
}

impl Span {
    #[must_use]
    pub fn slice<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        bytes
            .get(self.start..self.start.saturating_add(self.size))
            .unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderField {
    pub name: Span,
    pub value: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    pub method: Span,
    pub target: Span,
    pub version: Span,
    pub fields: Vec<HeaderField>,
    pub after: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderLimits {
    pub bytes: usize,
    pub line: usize,
    pub fields: usize,
}

impl Default for HeaderLimits {
    fn default() -> Self {
        Self {
            bytes: MO_LIMIT_MCP_HEADER_BYTES as usize,
            line: MO_LIMIT_MCP_LINE_BYTES as usize,
            fields: MO_LIMIT_MCP_HEADER_FIELDS as usize,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderProblem {
    Incomplete,
    Malformed,
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    pub host: String,
    pub port: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    pub bearer: Option<Span>,
    pub session: Option<Span>,
    pub stream: bool,
    pub delete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyPlan {
    Reject(i32),
    Fixed {
        length: usize,
        send_continue: bool,
        version: Option<String>,
    },
    Chunked {
        send_continue: bool,
        version: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyBounds {
    pub body: usize,
    pub ingress: usize,
    pub chunks: u64,
    pub line: usize,
    pub trailer_bytes: usize,
    pub trailer_fields: usize,
}

impl Default for BodyBounds {
    fn default() -> Self {
        Self {
            body: MO_LIMIT_MCP_BODY_BYTES as usize,
            ingress: MO_LIMIT_MCP_INGRESS_BYTES as usize,
            chunks: MO_LIMIT_MCP_CHUNKS,
            line: MO_LIMIT_MCP_LINE_BYTES as usize,
            trailer_bytes: MO_LIMIT_MCP_TRAILER_BYTES as usize,
            trailer_fields: MO_LIMIT_MCP_TRAILER_FIELDS as usize,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BodyPhase {
    Fixed(usize),
    SizeLine(Vec<u8>),
    Data(usize),
    DataCr,
    DataLf,
    TrailerLine(Vec<u8>),
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyDecoder {
    phase: BodyPhase,
    encoded: usize,
    decoded: usize,
    chunks: u64,
    trailer_bytes: usize,
    trailer_fields: usize,
}

impl BodyDecoder {
    #[must_use]
    pub fn fixed(length: usize) -> Self {
        Self {
            phase: if length == 0 {
                BodyPhase::Complete
            } else {
                BodyPhase::Fixed(length)
            },
            encoded: 0,
            decoded: 0,
            chunks: 0,
            trailer_bytes: 0,
            trailer_fields: 0,
        }
    }

    #[must_use]
    pub fn chunked() -> Self {
        Self {
            phase: BodyPhase::SizeLine(Vec::new()),
            encoded: 0,
            decoded: 0,
            chunks: 0,
            trailer_bytes: 0,
            trailer_fields: 0,
        }
    }

    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.phase == BodyPhase::Complete
    }

    pub fn feed(
        &mut self,
        bytes: &[u8],
        bounds: BodyBounds,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32> {
        let mut at = 0usize;
        while at < bytes.len() && self.phase != BodyPhase::Complete {
            if self.encoded >= bounds.ingress {
                return Err(413);
            }
            match &mut self.phase {
                BodyPhase::Fixed(remaining) | BodyPhase::Data(remaining) => {
                    let rem = *remaining;
                    if rem > bounds.body.saturating_sub(self.decoded) {
                        return Err(413);
                    }
                    let count = rem.min(bytes.len() - at);
                    if count > bounds.ingress.saturating_sub(self.encoded) {
                        return Err(413);
                    }
                    if count > 0 {
                        out.extend_from_slice(&bytes[at..at + count]);
                    }
                    at += count;
                    self.encoded += count;
                    self.decoded += count;
                    let is_fixed = matches!(self.phase, BodyPhase::Fixed(_));
                    if count == rem {
                        self.phase = if is_fixed {
                            BodyPhase::Complete
                        } else {
                            BodyPhase::DataCr
                        };
                    } else if is_fixed {
                        self.phase = BodyPhase::Fixed(rem - count);
                    } else {
                        self.phase = BodyPhase::Data(rem - count);
                    }
                }
                BodyPhase::SizeLine(line) => {
                    let value = bytes[at];
                    push_line_byte(line, value, bounds.line)?;
                    at += 1;
                    self.encoded += 1;
                    if value == b'\n' {
                        let size = match parse_chunk_size(
                            line,
                            bounds.body.saturating_sub(self.decoded),
                            bounds.line,
                        ) {
                            Ok(v) => v,
                            Err(HeaderProblem::TooLarge) => return Err(413),
                            Err(_) => return Err(400),
                        };
                        if size == 0 {
                            self.phase = BodyPhase::TrailerLine(Vec::new());
                        } else {
                            if self.chunks >= bounds.chunks {
                                return Err(413);
                            }
                            self.chunks += 1;
                            self.phase = BodyPhase::Data(size);
                        }
                    }
                }
                BodyPhase::DataCr => {
                    if bytes[at] != b'\r' {
                        return Err(400);
                    }
                    at += 1;
                    self.encoded += 1;
                    self.phase = BodyPhase::DataLf;
                }
                BodyPhase::DataLf => {
                    if bytes[at] != b'\n' {
                        return Err(400);
                    }
                    at += 1;
                    self.encoded += 1;
                    self.phase = BodyPhase::SizeLine(Vec::new());
                }
                BodyPhase::TrailerLine(line) => {
                    if self.trailer_bytes >= bounds.trailer_bytes {
                        return Err(413);
                    }
                    let value = bytes[at];
                    push_line_byte(line, value, bounds.line)?;
                    at += 1;
                    self.encoded += 1;
                    self.trailer_bytes += 1;
                    if value == b'\n' {
                        if line.len() == 2 {
                            self.phase = BodyPhase::Complete;
                        } else {
                            if self.trailer_fields >= bounds.trailer_fields {
                                return Err(413);
                            }
                            let finish = match line_end(line, 0, bounds.line) {
                                Ok(v) => v,
                                Err(HeaderProblem::TooLarge) => return Err(413),
                                Err(_) => return Err(400),
                            };
                            if parse_field(line, 0, finish).is_err() {
                                return Err(400);
                            }
                            self.trailer_fields += 1;
                            self.phase = BodyPhase::TrailerLine(Vec::new());
                        }
                    }
                }
                BodyPhase::Complete => break,
            }
        }
        Ok(self.phase == BodyPhase::Complete)
    }
}

fn push_line_byte(line: &mut Vec<u8>, value: u8, limit: usize) -> Result<(), i32> {
    let prev = line.last().copied();
    if (prev == Some(b'\r') && value != b'\n') || (value == b'\n' && prev != Some(b'\r')) {
        return Err(400);
    }
    if value == 0 || value == 127 || (value < 32 && !matches!(value, b'\t' | b'\n' | b'\r')) {
        return Err(400);
    }
    if !matches!(value, b'\n' | b'\r') && line.len() >= limit {
        return Err(413);
    }
    line.push(value);
    Ok(())
}

#[must_use]
pub fn is_token_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[must_use]
pub fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn line_end(bytes: &[u8], start: usize, limit: usize) -> Result<usize, HeaderProblem> {
    let mut at = start;
    while at < bytes.len() {
        let c = bytes[at];
        if c == b'\r' {
            let next = *bytes.get(at + 1).ok_or(HeaderProblem::Incomplete)?;
            if next != b'\n' {
                return Err(HeaderProblem::Malformed);
            }
            return Ok(at);
        }
        if c == b'\n' || c == 0 || c == 127 || (c < 32 && c != b'\t') {
            return Err(HeaderProblem::Malformed);
        }
        if at - start >= limit {
            return Err(HeaderProblem::TooLarge);
        }
        at += 1;
    }
    Err(HeaderProblem::Incomplete)
}

fn parse_request_line(bytes: &[u8], finish: usize) -> Result<(Span, Span, Span), HeaderProblem> {
    let mut at = 0usize;
    while at < finish {
        let c = bytes[at];
        if c == b' ' {
            break;
        }
        if !is_token_byte(c) {
            return Err(HeaderProblem::Malformed);
        }
        at += 1;
    }
    if at == 0 || at >= finish {
        return Err(HeaderProblem::Malformed);
    }
    let method = Span { start: 0, size: at };
    at += 1;
    let target_start = at;
    while at < finish {
        let c = bytes[at];
        if c == b' ' {
            break;
        }
        if c <= 32 || c >= 127 {
            return Err(HeaderProblem::Malformed);
        }
        at += 1;
    }
    if at == target_start || at >= finish {
        return Err(HeaderProblem::Malformed);
    }
    let target = Span {
        start: target_start,
        size: at - target_start,
    };
    at += 1;
    let version_start = at;
    while at < finish {
        let c = bytes[at];
        if c <= 32 || c >= 127 {
            return Err(HeaderProblem::Malformed);
        }
        at += 1;
    }
    if at == version_start {
        return Err(HeaderProblem::Malformed);
    }
    Ok((
        method,
        target,
        Span {
            start: version_start,
            size: at - version_start,
        },
    ))
}

fn parse_field(bytes: &[u8], start: usize, finish: usize) -> Result<HeaderField, HeaderProblem> {
    let mut at = start;
    while at < finish {
        let c = bytes[at];
        if c == b':' {
            break;
        }
        if !is_token_byte(c) {
            return Err(HeaderProblem::Malformed);
        }
        at += 1;
    }
    if at == start || at >= finish {
        return Err(HeaderProblem::Malformed);
    }
    let name = Span {
        start,
        size: at - start,
    };
    at += 1;
    while at < finish && matches!(bytes[at], b' ' | b'\t') {
        at += 1;
    }
    let mut last = finish;
    while last > at && matches!(bytes[last - 1], b' ' | b'\t') {
        last -= 1;
    }
    Ok(HeaderField {
        name,
        value: Span {
            start: at,
            size: last - at,
        },
    })
}

pub fn parse_headers(bytes: &[u8], limits: HeaderLimits) -> Result<RequestHead, HeaderProblem> {
    if bytes.len() > limits.bytes {
        return Err(HeaderProblem::TooLarge);
    }
    let first = line_end(bytes, 0, limits.line)?;
    let (method, target, version) = parse_request_line(bytes, first)?;
    let mut fields = Vec::new();
    let mut at = first + 2;
    loop {
        let finish = line_end(bytes, at, limits.line)?;
        if finish == at {
            return Ok(RequestHead {
                method,
                target,
                version,
                fields,
                after: finish + 2,
            });
        }
        if fields.len() >= limits.fields {
            return Err(HeaderProblem::TooLarge);
        }
        fields.push(parse_field(bytes, at, finish)?);
        at = finish + 2;
    }
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while matches!(bytes.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    at
}

pub fn parse_chunk_size(
    bytes: &[u8],
    maximum: usize,
    line_limit: usize,
) -> Result<usize, HeaderProblem> {
    if bytes.len() > line_limit + 2 {
        return Err(HeaderProblem::TooLarge);
    }
    let finish = line_end(bytes, 0, line_limit)?;
    if finish + 2 != bytes.len() {
        return Err(HeaderProblem::Malformed);
    }
    let mut at = 0usize;
    let mut size = 0usize;
    while at < finish {
        let digit = match bytes[at] {
            b'0'..=b'9' => (bytes[at] - b'0') as usize,
            b'A'..=b'F' => (bytes[at] - b'A' + 10) as usize,
            b'a'..=b'f' => (bytes[at] - b'a' + 10) as usize,
            _ => break,
        };
        if size > maximum / 16 || (size == maximum / 16 && digit > maximum % 16) {
            return Err(HeaderProblem::TooLarge);
        }
        size = size * 16 + digit;
        at += 1;
    }
    if at == 0 {
        return Err(HeaderProblem::Malformed);
    }
    while at < finish {
        at = skip_space(bytes, at);
        if at >= finish || bytes[at] != b';' {
            return Err(HeaderProblem::Malformed);
        }
        at = skip_space(bytes, at + 1);
        let name_start = at;
        while at < finish && is_token_byte(bytes[at]) {
            at += 1;
        }
        if at == name_start {
            return Err(HeaderProblem::Malformed);
        }
        let equal = skip_space(bytes, at);
        if equal < finish && bytes[equal] == b'=' {
            at = skip_space(bytes, equal + 1);
            if at >= finish {
                return Err(HeaderProblem::Malformed);
            }
            if bytes[at] == b'"' {
                at += 1;
                while at < finish && bytes[at] != b'"' {
                    if bytes[at] == b'\\' {
                        at += 1;
                        if at >= finish {
                            return Err(HeaderProblem::Malformed);
                        }
                    }
                    at += 1;
                }
                if at >= finish {
                    return Err(HeaderProblem::Malformed);
                }
                at += 1;
            } else {
                let value_start = at;
                while at < finish && is_token_byte(bytes[at]) {
                    at += 1;
                }
                if at == value_start {
                    return Err(HeaderProblem::Malformed);
                }
            }
        }
    }
    Ok(size)
}

fn is_ipv4(text: &str) -> bool {
    let mut count = 0usize;
    for part in text.split('.') {
        count += 1;
        let b = part.as_bytes();
        if b.is_empty() || b.len() > 3 || (b.len() > 1 && b[0] == b'0') {
            return false;
        }
        let mut value = 0u16;
        for &c in b {
            if !c.is_ascii_digit() {
                return false;
            }
            value = value * 10 + u16::from(c - b'0');
        }
        if value > 255 {
            return false;
        }
    }
    count == 4
}

fn is_ipv6(text: &str) -> bool {
    let halves: Vec<&str> = text.split("::").collect();
    if halves.len() > 2 {
        return false;
    }
    let parts: Vec<&str> = text.split(':').collect();
    let mut units = 0usize;
    for (index, part) in parts.iter().enumerate() {
        if !part.is_empty() {
            if part.contains('.') {
                if index != parts.len() - 1 || !is_ipv4(part) {
                    return false;
                }
                units += 2;
            } else {
                if part.len() > 4 || !part.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return false;
                }
                units += 1;
            }
        } else if halves.len() != 2 {
            return false;
        }
    }
    if halves.len() == 2 {
        let left = halves[0];
        let right = halves[1];
        if left.starts_with(':')
            || left.ends_with(':')
            || right.starts_with(':')
            || right.ends_with(':')
        {
            return false;
        }
        units < 8
    } else {
        units == 8
    }
}

fn is_reg_name(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut at = 0usize;
    while at < bytes.len() {
        let c = bytes[at];
        if c == b'%' {
            let Some(&h1) = bytes.get(at + 1) else {
                return false;
            };
            let Some(&h2) = bytes.get(at + 2) else {
                return false;
            };
            if !h1.is_ascii_hexdigit() || !h2.is_ascii_hexdigit() {
                return false;
            }
            at += 3;
        } else {
            let ok = c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    b'-' | b'.'
                        | b'_'
                        | b'~'
                        | b'!'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                );
            if !ok {
                return false;
            }
            at += 1;
        }
    }
    true
}

#[must_use]
pub fn parse_authority(text: &str) -> Option<Authority> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let (host, end_host) = if bytes[0] == b'[' {
        let close = bytes.iter().position(|&b| b == b']')?;
        let inside = &text[1..close];
        if !is_ipv6(inside) {
            return None;
        }
        (text[..=close].to_string(), close + 1)
    } else {
        let end = bytes.iter().position(|&b| b == b':').unwrap_or(bytes.len());
        if !is_reg_name(&bytes[..end]) {
            return None;
        }
        (text[..end].to_string(), end)
    };
    let mut port = "80".to_string();
    if end_host < bytes.len() {
        if bytes[end_host] != b':' {
            return None;
        }
        let digits = &bytes[end_host + 1..];
        let mut number = 0u32;
        for &c in digits {
            if !c.is_ascii_digit() {
                return None;
            }
            number = number * 10 + u32::from(c - b'0');
            if number > 65_535 {
                return None;
            }
        }
        if !digits.is_empty() {
            let mut start = 0usize;
            while start + 1 < digits.len() && digits[start] == b'0' {
                start += 1;
            }
            port = std::str::from_utf8(&digits[start..]).ok()?.to_string();
        }
    }
    Some(Authority { host, port })
}

#[must_use]
pub fn check_authorities(authorities: &[String]) -> bool {
    authorities.iter().all(|a| parse_authority(a).is_some())
}

#[must_use]
pub fn authority_equal(left: &Authority, right: &Authority) -> bool {
    left.port == right.port && left.host.eq_ignore_ascii_case(&right.host)
}

fn header_values(bytes: &[u8], head: &RequestHead, name: &[u8]) -> Vec<Span> {
    head.fields
        .iter()
        .filter(|f| f.name.slice(bytes).eq_ignore_ascii_case(name))
        .map(|f| f.value)
        .collect()
}

fn bearer_span(bytes: &[u8], head: &RequestHead) -> Option<Span> {
    let mut found: Option<Span> = None;
    for field in &head.fields {
        if field
            .name
            .slice(bytes)
            .eq_ignore_ascii_case(b"authorization")
        {
            if found.is_some() {
                return None;
            }
            found = Some(field.value);
        }
    }
    let part = found?;
    if part.size <= 6 {
        return None;
    }
    if !bytes
        .get(part.start..part.start + 6)?
        .eq_ignore_ascii_case(b"bearer")
    {
        return None;
    }
    let mut at = part.start + 6;
    if bytes.get(at) != Some(&b' ') {
        return None;
    }
    let finish = part.start + part.size;
    while at < finish && bytes[at] == b' ' {
        at += 1;
    }
    (at < finish).then_some(Span {
        start: at,
        size: finish - at,
    })
}

fn parse_authority_span(bytes: &[u8], span: Span) -> Option<Authority> {
    let slice = span.slice(bytes);
    if !slice.iter().all(|&c| (33..=126).contains(&c)) {
        return None;
    }
    let text = std::str::from_utf8(slice).ok()?;
    parse_authority(text)
}

pub fn inspect_request(
    bytes: &[u8],
    head: &RequestHead,
    authorities: &[String],
) -> Result<Access, i32> {
    if head.version.slice(bytes) != b"HTTP/1.1" {
        return Err(505);
    }
    let hosts = header_values(bytes, head, b"host");
    if hosts.len() != 1 {
        return Err(400);
    }
    let host = parse_authority_span(bytes, hosts[0]).ok_or(400)?;
    let mut effective = host;
    let mut path = head.target;
    let target_bytes = head.target.slice(bytes);
    if target_bytes.len() >= 7 && target_bytes[..7].eq_ignore_ascii_case(b"http://") {
        let mut at = head.target.start + 7;
        let finish = head.target.start + head.target.size;
        let start = at;
        while at < finish && !matches!(bytes[at], b'/' | b'?' | b'#') {
            at += 1;
        }
        effective = parse_authority_span(
            bytes,
            Span {
                start,
                size: at - start,
            },
        )
        .ok_or(400)?;
        path = Span {
            start: at,
            size: finish - at,
        };
    }
    let mut allowed = false;
    for entry in authorities {
        let Some(parsed) = parse_authority(entry) else {
            return Err(400);
        };
        if authority_equal(&effective, &parsed) {
            allowed = true;
        }
    }
    if !allowed {
        return Err(421);
    }
    if !header_values(bytes, head, b"origin").is_empty() {
        return Err(403);
    }
    if path.slice(bytes) != b"/mcp" {
        return Err(404);
    }
    let method_slice = head.method.slice(bytes);
    let stream = method_slice == b"GET";
    let delete = method_slice == b"DELETE";
    if !stream && !delete && method_slice != b"POST" {
        return Err(405);
    }
    let sessions = header_values(bytes, head, b"mcp-session-id");
    if sessions.len() > 1 {
        return Err(400);
    }
    Ok(Access {
        bearer: bearer_span(bytes, head),
        session: sessions.first().copied(),
        stream,
        delete,
    })
}

struct HeaderParam {
    name: Span,
    value: Span,
    quoted: bool,
}

struct HeaderItem {
    name: Span,
    params: Vec<HeaderParam>,
}

fn parse_header_items(bytes: &[u8], parts: &[Span]) -> Option<Vec<HeaderItem>> {
    let mut result = Vec::new();
    for part in parts {
        let finish = part.start + part.size;
        let mut at = part.start;
        loop {
            while at < finish && matches!(bytes[at], b' ' | b'\t') {
                at += 1;
            }
            let start = at;
            while at < finish && (is_token_byte(bytes[at]) || bytes[at] == b'/') {
                at += 1;
            }
            if at == start {
                return None;
            }
            let name = Span {
                start,
                size: at - start,
            };
            let mut params = Vec::new();
            while at < finish && matches!(bytes[at], b' ' | b'\t') {
                at += 1;
            }
            while at < finish && bytes[at] == b';' {
                at += 1;
                while at < finish && matches!(bytes[at], b' ' | b'\t') {
                    at += 1;
                }
                let pstart = at;
                while at < finish && is_token_byte(bytes[at]) {
                    at += 1;
                }
                if at == pstart {
                    return None;
                }
                let param_name = Span {
                    start: pstart,
                    size: at - pstart,
                };
                while at < finish && matches!(bytes[at], b' ' | b'\t') {
                    at += 1;
                }
                if at >= finish || bytes[at] != b'=' {
                    return None;
                }
                at += 1;
                while at < finish && matches!(bytes[at], b' ' | b'\t') {
                    at += 1;
                }
                if at >= finish {
                    return None;
                }
                let quoted = bytes[at] == b'"';
                if quoted {
                    at += 1;
                }
                let vstart = at;
                if quoted {
                    while at < finish && bytes[at] != b'"' {
                        if bytes[at] == b'\\' {
                            at += 1;
                            if at >= finish {
                                return None;
                            }
                        }
                        at += 1;
                    }
                    if at >= finish {
                        return None;
                    }
                } else {
                    while at < finish && is_token_byte(bytes[at]) {
                        at += 1;
                    }
                    if at == vstart {
                        return None;
                    }
                }
                params.push(HeaderParam {
                    name: param_name,
                    value: Span {
                        start: vstart,
                        size: at - vstart,
                    },
                    quoted,
                });
                if quoted {
                    at += 1;
                }
                while at < finish && matches!(bytes[at], b' ' | b'\t') {
                    at += 1;
                }
            }
            result.push(HeaderItem { name, params });
            if at == finish {
                break;
            }
            if bytes[at] != b',' {
                return None;
            }
            at += 1;
        }
    }
    Some(result)
}

fn parse_quality(bytes: &[u8], span: Span) -> Option<u16> {
    let s = span.slice(bytes);
    if s.is_empty() || s.len() > 5 || !matches!(s[0], b'0' | b'1') {
        return None;
    }
    if s.len() == 1 {
        return Some(u16::from(s[0] - b'0') * 1000);
    }
    if s[1] != b'.' {
        return None;
    }
    let mut q = 0u16;
    let mut scale = 100u16;
    for &c in &s[2..] {
        if !c.is_ascii_digit() || (s[0] == b'1' && c != b'0') {
            return None;
        }
        q += u16::from(c - b'0') * scale;
        scale /= 10;
    }
    Some(if s[0] == b'1' { 1000 } else { q })
}

fn accepts(bytes: &[u8], parts: &[Span], kind: &[u8], family: &[u8]) -> bool {
    let Some(parsed) = parse_header_items(bytes, parts) else {
        return false;
    };
    let mut specificity = -1i32;
    let mut best = 0u16;
    for item in parsed {
        let name = item.name.slice(bytes);
        let rank = if name.eq_ignore_ascii_case(kind) {
            2
        } else if name.eq_ignore_ascii_case(family) {
            1
        } else if name == b"*/*" {
            0
        } else {
            -1
        };
        let mut q = 1000u16;
        let mut seen_q = false;
        let mut parameters = 0usize;
        for param in item.params {
            if param.name.slice(bytes).eq_ignore_ascii_case(b"q") {
                if seen_q || param.quoted {
                    return false;
                }
                let Some(parsed_q) = parse_quality(bytes, param.value) else {
                    return false;
                };
                q = parsed_q;
                seen_q = true;
            } else if !seen_q {
                parameters += 1;
            }
        }
        if rank >= 0 && parameters == 0 && (rank > specificity || (rank == specificity && q > best))
        {
            specificity = rank;
            best = q;
        }
    }
    best > 0
}

fn protocol_version(bytes: &[u8], head: &RequestHead) -> Option<String> {
    let versions = header_values(bytes, head, b"mcp-protocol-version");
    if versions.is_empty() {
        return None;
    }
    if versions.len() == 1 && versions[0].slice(bytes) == b"2025-11-25" {
        Some("2025-11-25".to_string())
    } else {
        Some(String::new())
    }
}

fn parse_length(bytes: &[u8], span: Span) -> Option<usize> {
    let s = span.slice(bytes);
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let text = std::str::from_utf8(s).ok()?;
    let val = text.parse::<i64>().ok()?;
    usize::try_from(val).ok()
}

#[must_use]
pub fn stream_plan(bytes: &[u8], head: &RequestHead) -> i32 {
    if protocol_version(bytes, head).as_deref() == Some("") {
        return 400;
    }
    let accept = header_values(bytes, head, b"accept");
    if accept.is_empty() || !accepts(bytes, &accept, b"text/event-stream", b"text/*") {
        return 406;
    }
    if !header_values(bytes, head, b"transfer-encoding").is_empty() {
        return 400;
    }
    for part in header_values(bytes, head, b"content-length") {
        if parse_length(bytes, part) != Some(0) {
            return 400;
        }
    }
    0
}

#[must_use]
pub fn body_plan(bytes: &[u8], head: &RequestHead, body_limit: usize) -> BodyPlan {
    let Some(expects) = parse_header_items(bytes, &header_values(bytes, head, b"expect")) else {
        return BodyPlan::Reject(417);
    };
    for item in &expects {
        if !item.name.slice(bytes).eq_ignore_ascii_case(b"100-continue") || !item.params.is_empty()
        {
            return BodyPlan::Reject(417);
        }
    }
    let Some(types) = parse_header_items(bytes, &header_values(bytes, head, b"content-type"))
    else {
        return BodyPlan::Reject(415);
    };
    if types.len() != 1
        || !types[0]
            .name
            .slice(bytes)
            .eq_ignore_ascii_case(b"application/json")
    {
        return BodyPlan::Reject(415);
    }
    let accept = header_values(bytes, head, b"accept");
    if !accept.is_empty() && !accepts(bytes, &accept, b"application/json", b"application/*") {
        return BodyPlan::Reject(406);
    }
    let Some(encodings) =
        parse_header_items(bytes, &header_values(bytes, head, b"content-encoding"))
    else {
        return BodyPlan::Reject(415);
    };
    for item in &encodings {
        if !item.name.slice(bytes).eq_ignore_ascii_case(b"identity") || !item.params.is_empty() {
            return BodyPlan::Reject(415);
        }
    }
    let lengths = header_values(bytes, head, b"content-length");
    let transfers = header_values(bytes, head, b"transfer-encoding");
    if lengths.len() > 1 || (!lengths.is_empty() && !transfers.is_empty()) {
        return BodyPlan::Reject(400);
    }
    let version = protocol_version(bytes, head);
    let send_continue = !expects.is_empty();
    if !transfers.is_empty() {
        let Some(codings) = parse_header_items(bytes, &transfers) else {
            return BodyPlan::Reject(400);
        };
        let mut chunks = 0usize;
        for item in &codings {
            let name = item.name.slice(bytes);
            if name.is_empty() || !name.iter().copied().all(is_token_byte) {
                return BodyPlan::Reject(400);
            }
            if name.eq_ignore_ascii_case(b"chunked") {
                chunks += 1;
                if !item.params.is_empty() {
                    return BodyPlan::Reject(400);
                }
            }
        }
        let Some(last) = codings.last() else {
            return BodyPlan::Reject(400);
        };
        if chunks != 1 || !last.name.slice(bytes).eq_ignore_ascii_case(b"chunked") {
            return BodyPlan::Reject(400);
        }
        if codings.len() != 1 {
            return BodyPlan::Reject(501);
        }
        return BodyPlan::Chunked {
            send_continue,
            version,
        };
    }
    let mut size = 0usize;
    for part in lengths {
        let Some(parsed) = parse_length(bytes, part) else {
            return BodyPlan::Reject(400);
        };
        size = parsed;
    }
    if size > body_limit {
        return BodyPlan::Reject(413);
    }
    BodyPlan::Fixed {
        length: size,
        send_continue,
        version,
    }
}

#[must_use]
pub fn http_head(status: i32, body_bytes: usize) -> String {
    if status == 100 {
        return "HTTP/1.1 100 Continue\r\n\r\n".to_string();
    }
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        421 => "Misdirected Request",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "",
    };
    let mut headers = format!(
        "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Length: {body_bytes}\r\n"
    );
    if body_bytes > 0 {
        headers.push_str("Content-Type: application/json\r\n");
    }
    if status == 401 {
        headers.push_str("WWW-Authenticate: Bearer\r\n");
    } else if status == 405 {
        headers.push_str("Allow: GET, POST, DELETE\r\n");
    }
    headers.push_str("\r\n");
    headers
}

#[must_use]
pub fn http_response(status: i32, body: &str) -> Vec<u8> {
    let mut head = http_head(status, body.len());
    head.push_str(body);
    head.into_bytes()
}

#[must_use]
pub fn http_session_response(body: &str, session: &str) -> Vec<u8> {
    let head = http_head(200, body.len());
    let prefix = head.strip_suffix("\r\n").unwrap_or(&head);
    format!("{prefix}MCP-Session-Id: {session}\r\n\r\n{body}").into_bytes()
}

#[must_use]
pub fn stream_head() -> &'static [u8] {
    b"HTTP/1.1 200 OK\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Type: text/event-stream\r\n\r\n"
}

#[must_use]
pub fn list_changed_sse() -> &'static [u8] {
    b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n"
}
