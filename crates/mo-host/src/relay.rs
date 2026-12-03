//! Shared outbound target of a serialized SSE relay directive.

use mo_def::limits::{MO_LIMIT_API_SSE_RELAY_BODY_BYTES, MO_LIMIT_HOST_NAME};

use crate::relay_json::{JsonValue, find_json_field, parse_json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub secure: bool,
    pub authority: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

fn parse_port_str(raw: &str) -> Option<u16> {
    if raw.is_empty() || raw.len() > 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = raw.parse::<u32>().ok()?;
    if (1..=65535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

/// Validates and decomposes an `http://` or `https://` URL without fragment/control chars.
pub fn parse_outbound_url(raw: &str) -> Option<ParsedUrl> {
    if !raw.bytes().all(|b| b >= 33 && b != 0x7f) || raw.contains('#') {
        return None;
    }
    let (secure, rest) = if let Some(r) = raw.strip_prefix("http://") {
        (false, r)
    } else {
        let r = raw.strip_prefix("https://")?;
        (true, r)
    };

    let split_at = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..split_at];
    let tail = &rest[split_at..];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let inner = &after_open[..close];
        if inner.is_empty() || inner.contains('[') || !inner.contains(':') {
            return None;
        }
        let suffix = &after_open[close + 1..];
        let port = if suffix.is_empty() {
            if secure { 443 } else { 80 }
        } else {
            let p_str = suffix.strip_prefix(':')?;
            parse_port_str(p_str)?
        };
        (inner.to_string(), port)
    } else {
        let mut colon_iter = authority.match_indices(':');
        match (colon_iter.next(), colon_iter.next()) {
            (None, _) => (authority.to_string(), if secure { 443 } else { 80 }),
            (Some((idx, _)), None) => {
                let h = &authority[..idx];
                if h.is_empty() {
                    return None;
                }
                let p = parse_port_str(&authority[idx + 1..])?;
                (h.to_string(), p)
            }
            (Some(_), Some(_)) => return None,
        }
    };

    if host.is_empty() || host.len() > MO_LIMIT_HOST_NAME as usize {
        return None;
    }

    let path = if tail.is_empty() {
        "/".to_string()
    } else if tail.starts_with('/') {
        tail.to_string()
    } else {
        format!("/{tail}")
    };

    Some(ParsedUrl {
        secure,
        authority: authority.to_string(),
        host,
        port,
        path,
    })
}

pub type RelayFields = Vec<(String, JsonValue)>;

/// Reads the target and fields together so capability checks and execution agree.
pub fn parse_relay_target(raw: &str) -> Option<(RelayFields, ParsedUrl)> {
    let max_raw = (MO_LIMIT_API_SSE_RELAY_BODY_BYTES as usize).saturating_add(65536);
    if raw.len() > max_raw {
        return None;
    }
    let JsonValue::Object(fields) = parse_json(raw)? else {
        return None;
    };
    let JsonValue::String(url) = find_json_field(&fields, "url")? else {
        return None;
    };
    let target = parse_outbound_url(url)?;
    Some((fields, target))
}
