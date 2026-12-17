use std::collections::HashSet;

use crate::binary::push_json_string;

const MAX_JSON_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    #[must_use]
    pub fn int(n: i64) -> Self {
        Self::Number(n.to_string())
    }

    #[must_use]
    pub fn uint(n: u64) -> Self {
        Self::Number(n.to_string())
    }

    #[must_use]
    pub fn string(s: impl Into<String>) -> Self {
        Self::String(s.into())
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_object(&self) -> Option<&[(String, JsonValue)]> {
        match self {
            Self::Object(entries) => Some(entries.as_slice()),
            _ => None,
        }
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        find_json_field(self.as_object()?, key)
    }

    #[must_use]
    pub fn as_whole_i64(&self) -> Option<i64> {
        let Self::Number(raw) = self else {
            return None;
        };
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if raw.len() > 1 && raw.as_bytes()[0] == b'0' {
            return None;
        }
        raw.parse::<i64>().ok()
    }

    #[must_use]
    pub fn as_whole_u64(&self) -> Option<u64> {
        self.as_whole_i64().map(|n| n as u64)
    }

    #[must_use]
    pub fn to_compact_json(&self) -> String {
        let mut out = String::new();
        self.write_compact(&mut out);
        out
    }

    pub fn write_compact(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Number(raw) => out.push_str(raw),
            Self::String(text) => push_json_string(out, text),
            Self::Array(items) => {
                out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    item.write_compact(out);
                }
                out.push(']');
            }
            Self::Object(entries) => {
                out.push('{');
                for (idx, (k, v)) in entries.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    push_json_string(out, k);
                    out.push(':');
                    v.write_compact(out);
                }
                out.push('}');
            }
        }
    }

    #[must_use]
    pub fn compact_byte_len(&self) -> usize {
        match self {
            Self::Null => 4,
            Self::Bool(true) => 4,
            Self::Bool(false) => 5,
            Self::Number(raw) => raw.len(),
            Self::String(text) => json_string_byte_len(text),
            Self::Array(items) => {
                let mut size = 2;
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        size += 1;
                    }
                    size += item.compact_byte_len();
                }
                size
            }
            Self::Object(entries) => {
                let mut size = 2;
                for (idx, (k, v)) in entries.iter().enumerate() {
                    if idx > 0 {
                        size += 1;
                    }
                    size += json_string_byte_len(k) + 1 + v.compact_byte_len();
                }
                size
            }
        }
    }

    #[must_use]
    pub fn equal_unordered(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.equal_unordered(y))
            }
            (Self::Object(a), Self::Object(b)) => {
                if a.len() != b.len() {
                    return false;
                }
                a.iter()
                    .all(|(k, v)| find_json_field(b, k).is_some_and(|ov| v.equal_unordered(ov)))
            }
            _ => false,
        }
    }
}

#[must_use]
pub fn json_string_byte_len(text: &str) -> usize {
    let mut size = text.len() + 2;
    for b in text.bytes() {
        match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => size += 1,
            0x00..=0x1f => size += 5,
            _ => {}
        }
    }
    size
}

pub fn find_json_field<'a>(entries: &'a [(String, JsonValue)], key: &str) -> Option<&'a JsonValue> {
    entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub fn parse_json(raw: &str) -> Option<JsonValue> {
    parse_json_with(raw, MAX_JSON_DEPTH, false)
}

pub fn parse_json_strict(raw: &str, max_depth: usize) -> Option<JsonValue> {
    parse_json_with(raw, max_depth, true)
}

fn parse_json_with(raw: &str, max_depth: usize, strict: bool) -> Option<JsonValue> {
    let mut parser = JsonParser {
        bytes: raw.as_bytes(),
        pos: 0,
        max_depth,
        strict,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos == parser.bytes.len() {
        Some(val)
    } else {
        None
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    max_depth: usize,
    strict: bool,
}

impl JsonParser<'_> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn consume(&mut self, expected: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            true
        } else {
            false
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonValue> {
        if depth >= self.max_depth {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.consume(b"true").then_some(JsonValue::Bool(true)),
            b'f' => self.consume(b"false").then_some(JsonValue::Bool(false)),
            b'n' => self.consume(b"null").then_some(JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => None,
        }
    }

    fn parse_number(&mut self) -> Option<JsonValue> {
        let full_start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let start = self.pos;
        match self.peek()? {
            b'0' => {
                self.pos += 1;
                if self.strict && matches!(self.peek(), Some(b'0'..=b'9')) {
                    return None;
                }
                while !self.strict && matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            b'1'..=b'9' => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.pos == start {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let fstart = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == fstart {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let estart = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == estart {
                return None;
            }
        }
        let num_str = std::str::from_utf8(&self.bytes[full_start..self.pos])
            .ok()?
            .to_string();
        Some(JsonValue::Number(num_str))
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let hex = self.bytes.get(self.pos..self.pos + 4)?;
        let s = std::str::from_utf8(hex).ok()?;
        let v = u16::from_str_radix(s, 16).ok()?;
        self.pos += 4;
        Some(v)
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let mut out = Vec::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return String::from_utf8(out).ok();
            }
            if b < 0x20 {
                return None;
            }
            if b == b'\\' {
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push(b'"'),
                    b'\\' => out.push(b'\\'),
                    b'/' => out.push(b'/'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        let ch = if (0xD800..=0xDBFF).contains(&code) {
                            if !self.consume(b"\\u") {
                                return None;
                            }
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            let cp = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            char::from_u32(cp)?
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return None;
                        } else {
                            char::from_u32(u32::from(code))?
                        };
                        let mut tmp = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                    }
                    _ => return None,
                }
            } else {
                out.push(b);
            }
        }
        None
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b']' => {
                    self.pos += 1;
                    return Some(JsonValue::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1;
        self.skip_ws();
        let mut entries: Vec<(String, JsonValue)> = Vec::new();
        let mut seen: Option<HashSet<String>> = None;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            let k = self.parse_string()?;
            if self.strict {
                if let Some(ref mut set) = seen {
                    if !set.insert(k.clone()) {
                        return None;
                    }
                } else if entries.iter().any(|(existing, _)| existing == &k) {
                    return None;
                } else if entries.len() >= 16 {
                    let mut set: HashSet<String> =
                        entries.iter().map(|(ek, _)| ek.clone()).collect();
                    set.insert(k.clone());
                    seen = Some(set);
                }
            }
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            let v = self.parse_value(depth)?;
            entries.push((k, v));
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b'}' => {
                    self.pos += 1;
                    return Some(JsonValue::Object(entries));
                }
                _ => return None,
            }
        }
    }
}
