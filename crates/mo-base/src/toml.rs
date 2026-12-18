use std::collections::HashSet;

use thiserror::Error;

use crate::utf8::is_valid_utf8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TomlValue {
    String(String),
    Array(Vec<String>),
    InlineTable(Vec<(String, TomlValue)>),
}

impl TomlValue {
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_array(&self) -> Option<&[String]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_inline_table(&self) -> Option<&[(String, TomlValue)]> {
        match self {
            Self::InlineTable(entries) => Some(entries.as_slice()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TomlSection {
    pub name: String,
    pub entries: Vec<(String, TomlValue)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TomlDocument {
    pub sections: Vec<TomlSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TomlError {
    #[error("contains a NUL byte")]
    NulByte,
    #[error("is not valid UTF-8")]
    InvalidUtf8,
    #[error("contains an invalid control byte")]
    ControlByte,
    #[error("unterminated string")]
    UnterminatedString,
    #[error("malformed section header")]
    MalformedSection,
    #[error("duplicate section '[{0}]'")]
    DuplicateSection(String),
    #[error("key appears outside any section")]
    KeyOutsideSection,
    #[error("invalid key")]
    InvalidKey,
    #[error("expected '=' after key")]
    MissingEquals,
    #[error("forbidden Layer-0 execution key '{0}'")]
    ForbiddenExecKey(String),
    #[error("invalid value for key '{key}'")]
    InvalidValue {
        section: String,
        key: String,
        in_table: bool,
    },
    #[error("trailing comma in inline table")]
    TrailingComma,
    #[error("unexpected trailing tokens")]
    TrailingTokens,
    #[error("duplicate key '{key}'")]
    DuplicateKey {
        section: String,
        key: String,
        in_table: bool,
    },
}

#[must_use]
pub fn is_forbidden_exec_key(name: &str) -> bool {
    name.split('.').any(|seg| {
        matches!(
            seg.to_ascii_lowercase().as_str(),
            "build" | "hooks" | "scripts" | "postinstall" | "preinstall" | "macros"
        )
    })
}

pub fn parse_toml_bytes(raw: &[u8]) -> Result<TomlDocument, TomlError> {
    if raw.contains(&0) {
        return Err(TomlError::NulByte);
    }
    if !is_valid_utf8(raw) {
        return Err(TomlError::InvalidUtf8);
    }
    let text = std::str::from_utf8(raw).map_err(|_| TomlError::InvalidUtf8)?;
    parse_toml_str(text)
}

pub fn parse_toml_str(text: &str) -> Result<TomlDocument, TomlError> {
    if text.as_bytes().contains(&0) {
        return Err(TomlError::NulByte);
    }
    let mut sections: Vec<TomlSection> = Vec::new();
    let mut seen_sections: HashSet<String> = HashSet::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for raw_line in text.split('\n') {
        let line_full = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let clean = strip_comment_and_validate(line_full)?;
        let trimmed = clean.trim_matches([' ', '\t']);
        if trimmed.is_empty() {
            continue;
        }
        let bytes = trimmed.as_bytes();
        if bytes[0] == b'[' {
            if *bytes.last().unwrap_or(&0) != b']' {
                return Err(TomlError::MalformedSection);
            }
            let sec_name = trimmed[1..trimmed.len() - 1].trim_matches([' ', '\t']);
            if sec_name.is_empty() {
                return Err(TomlError::MalformedSection);
            }
            if is_forbidden_exec_key(sec_name) {
                return Err(TomlError::ForbiddenExecKey(sec_name.to_string()));
            }
            if !seen_sections.insert(sec_name.to_string()) {
                return Err(TomlError::DuplicateSection(sec_name.to_string()));
            }
            seen_keys.clear();
            sections.push(TomlSection {
                name: sec_name.to_string(),
                entries: Vec::new(),
            });
            continue;
        }

        let Some(current) = sections.last_mut() else {
            return Err(TomlError::KeyOutsideSection);
        };

        let mut pos = 0usize;
        let key = parse_bare_key(trimmed, &mut pos).ok_or(TomlError::InvalidKey)?;
        skip_ws(bytes, &mut pos);
        if bytes.get(pos) != Some(&b'=') {
            return Err(TomlError::MissingEquals);
        }
        pos += 1;
        skip_ws(bytes, &mut pos);

        if is_forbidden_exec_key(key) {
            return Err(TomlError::ForbiddenExecKey(key.to_string()));
        }
        if !seen_keys.insert(key.to_string()) {
            return Err(TomlError::DuplicateKey {
                section: current.name.clone(),
                key: key.to_string(),
                in_table: false,
            });
        }

        let val = parse_value(trimmed, &mut pos, &current.name, key, true)?;
        skip_ws(bytes, &mut pos);
        if pos != bytes.len() {
            return Err(TomlError::TrailingTokens);
        }
        current.entries.push((key.to_string(), val));
    }

    Ok(TomlDocument { sections })
}

fn strip_comment_and_validate(line: &str) -> Result<&str, TomlError> {
    let lb = line.as_bytes();
    let mut in_quotes = false;
    let mut clean_end = lb.len();
    let mut i = 0usize;
    while i < lb.len() {
        let c = lb[i];
        if !in_quotes && c == b'#' {
            clean_end = i;
            break;
        }
        if (c < 0x20 && c != b'\t') || c == 0x7f {
            return Err(TomlError::ControlByte);
        }
        if c == b'"' {
            in_quotes = !in_quotes;
        } else if in_quotes && c == b'\\' && i + 1 < lb.len() {
            i += 1;
        }
        i += 1;
    }
    if in_quotes {
        return Err(TomlError::UnterminatedString);
    }
    Ok(&line[..clean_end])
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && (bytes[*pos] == b' ' || bytes[*pos] == b'\t') {
        *pos += 1;
    }
}

fn is_bare_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn parse_bare_key<'a>(s: &'a str, pos: &mut usize) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let start = *pos;
    while *pos < bytes.len() && is_bare_char(bytes[*pos]) {
        *pos += 1;
    }
    if *pos == start {
        None
    } else {
        Some(&s[start..*pos])
    }
}

fn parse_value(
    s: &str,
    pos: &mut usize,
    section: &str,
    key: &str,
    allow_inline_table: bool,
) -> Result<TomlValue, TomlError> {
    let bytes = s.as_bytes();
    let in_table = !allow_inline_table;
    match bytes.get(*pos) {
        Some(&b'"') => {
            parse_string(s, pos)
                .map(TomlValue::String)
                .ok_or_else(|| TomlError::InvalidValue {
                    section: section.to_string(),
                    key: key.to_string(),
                    in_table,
                })
        }
        Some(&b'[') => parse_string_array(s, pos)
            .map(TomlValue::Array)
            .ok_or_else(|| TomlError::InvalidValue {
                section: section.to_string(),
                key: key.to_string(),
                in_table,
            }),
        Some(&b'{') if allow_inline_table => {
            parse_inline_table(s, pos, section).map(TomlValue::InlineTable)
        }
        _ => Err(TomlError::InvalidValue {
            section: section.to_string(),
            key: key.to_string(),
            in_table,
        }),
    }
}

fn parse_string(s: &str, pos: &mut usize) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.get(*pos) != Some(&b'"') {
        return None;
    }
    *pos += 1;
    let mut out = Vec::with_capacity(bytes.len().saturating_sub(*pos));
    while *pos < bytes.len() {
        let c = bytes[*pos];
        *pos += 1;
        if c == b'"' {
            return String::from_utf8(out).ok();
        }
        if c < 0x20 || c == 0x7f {
            return None;
        }
        if c == b'\\' {
            let esc = *bytes.get(*pos)?;
            *pos += 1;
            match esc {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    None
}

fn parse_string_array(s: &str, pos: &mut usize) -> Option<Vec<String>> {
    let bytes = s.as_bytes();
    if bytes.get(*pos) != Some(&b'[') {
        return None;
    }
    *pos += 1;
    let mut out = Vec::new();
    loop {
        skip_ws(bytes, pos);
        if bytes.get(*pos) == Some(&b']') {
            *pos += 1;
            return Some(out);
        }
        if !out.is_empty() {
            if bytes.get(*pos) != Some(&b',') {
                return None;
            }
            *pos += 1;
            skip_ws(bytes, pos);
            if bytes.get(*pos) == Some(&b']') {
                *pos += 1;
                return Some(out);
            }
        }
        out.push(parse_string(s, pos)?);
    }
}

fn parse_inline_table(
    s: &str,
    pos: &mut usize,
    section: &str,
) -> Result<Vec<(String, TomlValue)>, TomlError> {
    let bytes = s.as_bytes();
    if bytes.get(*pos) != Some(&b'{') {
        return Err(TomlError::InvalidValue {
            section: section.to_string(),
            key: "{".to_string(),
            in_table: false,
        });
    }
    *pos += 1;
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    skip_ws(bytes, pos);
    if bytes.get(*pos) == Some(&b'}') {
        *pos += 1;
        return Ok(out);
    }
    loop {
        skip_ws(bytes, pos);
        let key = parse_bare_key(s, pos).ok_or(TomlError::InvalidKey)?;
        skip_ws(bytes, pos);
        if bytes.get(*pos) != Some(&b'=') {
            return Err(TomlError::MissingEquals);
        }
        *pos += 1;
        skip_ws(bytes, pos);
        if is_forbidden_exec_key(key) {
            return Err(TomlError::ForbiddenExecKey(key.to_string()));
        }
        if !seen.insert(key.to_string()) {
            return Err(TomlError::DuplicateKey {
                section: section.to_string(),
                key: key.to_string(),
                in_table: true,
            });
        }
        let val = parse_value(s, pos, section, key, false)?;
        out.push((key.to_string(), val));
        skip_ws(bytes, pos);
        match bytes.get(*pos) {
            Some(&b'}') => {
                *pos += 1;
                return Ok(out);
            }
            Some(&b',') => {
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b'}') {
                    return Err(TomlError::TrailingComma);
                }
            }
            _ => return Err(TomlError::TrailingTokens),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_strings_arrays_and_inline_tables() {
        let src = r#"
# comment
[package]
name = "demo"
version = "0.1.0" # inline comment

[dependencies]
web = { path = "../web", allow = ["Files", "Clock"] }
empty = {}
"#;
        let doc = parse_toml_bytes(src.as_bytes()).expect("valid toml");
        assert_eq!(doc.sections.len(), 2);
        assert_eq!(doc.sections[0].name, "package");
        assert_eq!(doc.sections[0].entries[0].1.as_str(), Some("demo"));
        assert_eq!(doc.sections[1].name, "dependencies");
        let web = doc.sections[1].entries[0]
            .1
            .as_inline_table()
            .expect("inline table");
        assert_eq!(web[0].0, "path");
        assert_eq!(web[0].1.as_str(), Some("../web"));
        assert_eq!(
            web[1].1.as_array(),
            Some(&["Files".to_string(), "Clock".to_string()][..])
        );
        assert_eq!(
            doc.sections[1].entries[1].1.as_inline_table(),
            Some(&[][..])
        );
    }

    #[test]
    fn rejects_layer0_forbidden_keys_in_sections_keys_and_tables() {
        for forbidden in [
            "build",
            "hooks",
            "scripts",
            "postinstall",
            "preinstall",
            "macros",
            "package.hooks",
            "POSTINSTALL",
        ] {
            let sec = format!("[{forbidden}]\na = \"1\"\n");
            assert!(
                matches!(parse_toml_str(&sec), Err(TomlError::ForbiddenExecKey(_))),
                "section {forbidden}"
            );
            let key = format!("[package]\n{forbidden} = \"x\"\n");
            if !forbidden.contains('.') {
                assert!(
                    matches!(parse_toml_str(&key), Err(TomlError::ForbiddenExecKey(_))),
                    "key {forbidden}"
                );
                let tbl = format!("[dependencies]\na = {{ {forbidden} = \"x\" }}\n");
                assert!(
                    matches!(parse_toml_str(&tbl), Err(TomlError::ForbiddenExecKey(_))),
                    "inline key {forbidden}"
                );
            }
        }
    }

    #[test]
    fn rejects_malformed_inputs_and_control_bytes() {
        assert_eq!(
            parse_toml_bytes(b"[a]\nk = \"x\"\0"),
            Err(TomlError::NulByte)
        );
        assert_eq!(parse_toml_bytes(&[0xff, 0xfe]), Err(TomlError::InvalidUtf8));
        assert_eq!(
            parse_toml_str("[a]\nk = \"x\"\x07\n"),
            Err(TomlError::ControlByte)
        );
        assert_eq!(
            parse_toml_str("[a]\nk = \"unterminated\n"),
            Err(TomlError::UnterminatedString)
        );
        assert_eq!(
            parse_toml_str("[broken\n"),
            Err(TomlError::MalformedSection)
        );
        assert_eq!(
            parse_toml_str("[a]\n[a]\n"),
            Err(TomlError::DuplicateSection("a".to_string()))
        );
        assert_eq!(
            parse_toml_str("k = \"v\"\n"),
            Err(TomlError::KeyOutsideSection)
        );
        assert_eq!(
            parse_toml_str("[a]\nk = \"1\"\nk = \"2\"\n"),
            Err(TomlError::DuplicateKey {
                section: "a".to_string(),
                key: "k".to_string(),
                in_table: false,
            })
        );
        assert_eq!(
            parse_toml_str("[a]\nk = { p = \"1\", }\n"),
            Err(TomlError::TrailingComma)
        );
        assert_eq!(
            parse_toml_str("[a]\nk = \"1\" extra\n"),
            Err(TomlError::TrailingTokens)
        );
        assert_eq!(
            parse_toml_str("[a]\nk = \"bad\\q\"\n"),
            Err(TomlError::InvalidValue {
                section: "a".to_string(),
                key: "k".to_string(),
                in_table: false,
            })
        );
    }

    #[test]
    fn handles_string_escapes_and_trailing_array_comma() {
        let src =
            "[kit]\nname = \"a\\\"b\\\\c\\n\\r\\t#notcomment\"\nfiles = [\"a.mo\", \"b.mo\",]\n";
        let doc = parse_toml_str(src).expect("escapes");
        assert_eq!(
            doc.sections[0].entries[0].1.as_str(),
            Some("a\"b\\c\n\r\t#notcomment")
        );
        assert_eq!(
            doc.sections[0].entries[1].1.as_array(),
            Some(&["a.mo".to_string(), "b.mo".to_string()][..])
        );
    }
}
