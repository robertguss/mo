use mo_syntax::{NodeId, SyntaxKind, SyntaxTree, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MapKeyCategory {
    None = 0,
    Number = 1,
    Text = 2,
    Char = 3,
    Bool = 4,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapLiteralKey {
    pub bytes: Vec<u8>,
    pub category: MapKeyCategory,
    pub negative: bool,
}

impl MapLiteralKey {
    #[must_use]
    pub const fn none() -> Self {
        Self {
            bytes: Vec::new(),
            category: MapKeyCategory::None,
            negative: false,
        }
    }

    #[must_use]
    pub const fn is_present(&self) -> bool {
        !matches!(self.category, MapKeyCategory::None)
    }

    #[must_use]
    pub fn cmp_canonical(&self, other: &Self) -> std::cmp::Ordering {
        self.category
            .cmp(&other.category)
            .then_with(|| self.negative.cmp(&other.negative))
            .then_with(|| self.bytes.len().cmp(&other.bytes.len()))
            .then_with(|| self.bytes.cmp(&other.bytes))
    }
}

pub trait MapKeyBudget {
    fn charge_work(&mut self, amount: usize) -> bool;
    fn charge_bytes(&mut self, bytes: usize) -> bool;
}

const fn hex_digit(c: u8) -> u32 {
    if c >= b'a' {
        (c - b'a') as u32 + 10
    } else if c >= b'A' {
        (c - b'A') as u32 + 10
    } else {
        (c - b'0') as u32
    }
}

fn charge_alloc(budget: &mut impl MapKeyBudget, bytes: usize) -> bool {
    budget.charge_work(bytes) && budget.charge_bytes(bytes)
}

fn canonicalize_number(
    budget: &mut impl MapKeyBudget,
    text: &[u8],
    is_decimal: bool,
    mut negative: bool,
) -> Option<MapLiteralKey> {
    let length = text.len();
    let base: u32 = if length > 2 && text[1] == b'x' {
        16
    } else if length > 2 && text[1] == b'b' {
        2
    } else {
        10
    };
    let digit_cap = length.checked_mul(2)?.checked_add(1)?;
    if !charge_alloc(budget, digit_cap) || !budget.charge_work(length) {
        return None;
    }
    let mut digits = vec![0u8; digit_cap];
    let mut used = 0usize;
    let mut places = 0usize;

    if base == 10 {
        let mut fraction = is_decimal;
        for &c in text.iter().rev() {
            if c == b'_' {
                continue;
            }
            if c == b'.' {
                fraction = false;
                continue;
            }
            digits[used] = hex_digit(c) as u8;
            used += 1;
            if fraction {
                places += 1;
            }
        }
    } else {
        used = 1;
        digits[0] = 0;
        for &c in &text[2..] {
            if c == b'_' {
                continue;
            }
            let mut carry = hex_digit(c);
            debug_assert!(carry < base);
            if !budget.charge_work(used + 2) {
                return None;
            }
            for d in &mut digits[..used] {
                let value = u32::from(*d) * base + carry;
                *d = (value % 10) as u8;
                carry = value / 10;
            }
            while carry != 0 {
                debug_assert!(used < digit_cap);
                digits[used] = (carry % 10) as u8;
                used += 1;
                carry /= 10;
            }
        }
    }
    debug_assert!(used != 0);

    if !budget.charge_work(2 * used) {
        return None;
    }
    while used > 1 && digits[used - 1] == 0 {
        used -= 1;
    }
    let mut first = 0usize;
    if used == 1 && digits[0] == 0 {
        negative = false;
        places = 0;
    } else {
        while places != 0 && digits[first] == 0 {
            first += 1;
            used -= 1;
            places -= 1;
        }
    }

    let size = used.max(places) + 2;
    if !charge_alloc(budget, size) || !budget.charge_work(size) {
        return None;
    }
    let mut bytes = Vec::with_capacity(size);
    if used <= places {
        bytes.push(b'0');
        bytes.push(b'.');
        bytes.extend(std::iter::repeat_n(b'0', places - used));
    }
    for i in (1..=used).rev() {
        bytes.push(b'0' + digits[first + i - 1]);
        if places != 0 && i - 1 == places {
            bytes.push(b'.');
        }
    }
    debug_assert!(bytes.len() <= size);
    Some(MapLiteralKey {
        bytes,
        category: MapKeyCategory::Number,
        negative,
    })
}

fn encode_utf8(c: u32, out: &mut Vec<u8>) {
    if c < 0x80 {
        out.push(c as u8);
    } else if c < 0x800 {
        out.push((0xc0 | (c >> 6)) as u8);
        out.push((0x80 | (c & 63)) as u8);
    } else if c < 0x10000 {
        out.push((0xe0 | (c >> 12)) as u8);
        out.push((0x80 | ((c >> 6) & 63)) as u8);
        out.push((0x80 | (c & 63)) as u8);
    } else {
        out.push((0xf0 | (c >> 18)) as u8);
        out.push((0x80 | ((c >> 12) & 63)) as u8);
        out.push((0x80 | ((c >> 6) & 63)) as u8);
        out.push((0x80 | (c & 63)) as u8);
    }
}

fn canonicalize_decoded(
    budget: &mut impl MapKeyBudget,
    text: &[u8],
    is_char: bool,
) -> Option<MapLiteralKey> {
    let length = text.len();
    let quote = if length >= 6 && text[0] == b'"' && text[1] == b'"' && text[2] == b'"' {
        3
    } else {
        1
    };
    debug_assert!(length >= 2 * quote);
    if !budget.charge_work(length.saturating_mul(3)) {
        return None;
    }
    let mut begin = quote;
    let mut end = length - quote;
    let mut indent = 0usize;
    if quote == 3 {
        while begin < end && text[begin] != b'\n' {
            begin += 1;
        }
        debug_assert!(begin < end);
        begin += 1;
        let mut closing = end;
        while closing > begin && text[closing - 1] == b' ' {
            closing -= 1;
        }
        indent = end - closing;
        end = if closing > begin { closing - 1 } else { begin };
        if end > begin && text[end - 1] == b'\r' {
            end -= 1;
        }
    }
    if !charge_alloc(budget, (end - begin) + 1) {
        return None;
    }
    let mut bytes = Vec::with_capacity(end - begin);
    let mut line_start = quote == 3;
    let mut i = begin;
    while i < end {
        if line_start {
            let mut spaces = 0usize;
            while i < end && spaces < indent && text[i] == b' ' {
                i += 1;
                spaces += 1;
            }
            line_start = false;
            if i == end {
                break;
            }
        }
        let mut c = text[i];
        if quote == 3 && c == b'\r' {
            debug_assert!(i + 1 < end && text[i + 1] == b'\n');
            i += 1;
            c = b'\n';
        }
        if quote == 3 && c == b'\n' {
            line_start = true;
        }
        if c != b'\\' {
            bytes.push(c);
            i += 1;
            continue;
        }
        i += 1;
        debug_assert!(i < end);
        c = text[i];
        if c == b'u' {
            i += 1;
            debug_assert!(i < end && text[i] == b'{');
            let mut scalar = 0u32;
            i += 1;
            while i < end && text[i] != b'}' {
                scalar = scalar * 16 + hex_digit(text[i]);
                i += 1;
            }
            encode_utf8(scalar, &mut bytes);
        } else {
            let decoded = match c {
                b'n' => b'\n',
                b't' => b'\t',
                b'r' => b'\r',
                other => other,
            };
            bytes.push(decoded);
        }
        i += 1;
    }
    Some(MapLiteralKey {
        bytes,
        category: if is_char {
            MapKeyCategory::Char
        } else {
            MapKeyCategory::Text
        },
        negative: false,
    })
}

#[must_use]
pub fn canonicalize_map_literal_key(
    budget: &mut impl MapKeyBudget,
    tree: &SyntaxTree,
    mut node_id: NodeId,
) -> Option<MapLiteralKey> {
    let mut negative = false;
    let mut numeric = false;
    loop {
        let node = tree.node(node_id);
        match node.kind {
            SyntaxKind::Group => {
                if !budget.charge_work(1) {
                    return None;
                }
                debug_assert_eq!(node.children.len(), 1);
                node_id = node.children[0]?;
            }
            SyntaxKind::Negate => {
                if !budget.charge_work(1) {
                    return None;
                }
                debug_assert_eq!(node.children.len(), 1);
                negative = !negative;
                numeric = true;
                node_id = node.children[0]?;
            }
            SyntaxKind::Prefix => {
                if !budget.charge_work(1) {
                    return None;
                }
                debug_assert!(node.children.len() >= 3);
                if !budget.charge_work(node.children.len() - 1) {
                    return None;
                }
                for child in &node.children[..node.children.len() - 1] {
                    let cid = (*child)?;
                    if tree.node(cid).token != TokenKind::Minus {
                        return Some(MapLiteralKey::none());
                    }
                    negative = !negative;
                }
                numeric = true;
                node_id = (*node.children.last()?)?;
            }
            _ => break,
        }
    }

    let node = tree.node(node_id);
    match node.kind {
        SyntaxKind::Int | SyntaxKind::Decimal => {
            let text = tree.node_text(node_id)?;
            canonicalize_number(budget, text, node.kind == SyntaxKind::Decimal, negative)
        }
        _ if numeric => Some(MapLiteralKey::none()),
        SyntaxKind::Text | SyntaxKind::Char => {
            let text = tree.node_text(node_id)?;
            canonicalize_decoded(budget, text, node.kind == SyntaxKind::Char)
        }
        SyntaxKind::Byte => {
            let text = tree.node_text(node_id)?;
            let Some(byte) = mo_syntax::decode_byte_literal(text) else {
                return Some(MapLiteralKey::none());
            };
            let digits = byte.to_string().into_bytes();
            if !charge_alloc(budget, digits.len()) {
                return None;
            }
            Some(MapLiteralKey {
                bytes: digits,
                category: MapKeyCategory::Number,
                negative: false,
            })
        }
        SyntaxKind::True => Some(MapLiteralKey {
            bytes: vec![b'1'],
            category: MapKeyCategory::Bool,
            negative: false,
        }),
        SyntaxKind::False => Some(MapLiteralKey {
            bytes: vec![b'0'],
            category: MapKeyCategory::Bool,
            negative: false,
        }),
        _ => Some(MapLiteralKey::none()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_base::{DiagBag, SourceMap};
    use mo_syntax::parse_module;

    struct TestBudget {
        work: usize,
        bytes: usize,
    }

    impl MapKeyBudget for TestBudget {
        fn charge_work(&mut self, amount: usize) -> bool {
            if amount > self.work {
                return false;
            }
            self.work -= amount;
            true
        }

        fn charge_bytes(&mut self, bytes: usize) -> bool {
            if bytes > self.bytes {
                return false;
            }
            self.bytes -= bytes;
            true
        }
    }

    fn collect_map_keys(
        tree: &SyntaxTree,
        nid: NodeId,
        budget: &mut TestBudget,
        out: &mut Vec<Option<MapLiteralKey>>,
    ) {
        let node = tree.node(nid);
        if node.kind == SyntaxKind::MapEntry {
            if let Some(key_node) = node.children.first().copied().flatten() {
                out.push(canonicalize_map_literal_key(budget, tree, key_node));
            }
            return;
        }
        for child in node.children.iter().copied().flatten() {
            collect_map_keys(tree, child, budget, out);
        }
    }

    fn parse_map_keys(src: &str, work: usize, bytes: usize) -> Vec<Option<MapLiteralKey>> {
        let mut sources = SourceMap::new();
        let fid = sources
            .add_bytes(b"keys.mo".to_vec(), src.as_bytes().to_vec())
            .expect("add source");
        let mut diags = DiagBag::new();
        let parsed = parse_module(&sources, fid, &mut diags).expect("parse module");
        let mut out = Vec::new();
        let mut budget = TestBudget { work, bytes };
        collect_map_keys(&parsed.tree, parsed.root, &mut budget, &mut out);
        out
    }

    #[test]
    fn canonicalize_map_literal_keys_covers_bases_escapes_multiline_and_budgets() {
        let src = "module Keys\n\nfn m(x: Int) : Int\n  _ = {\n    0xFF_00: 1,\n    0b1010_01: 2,\n    -0: 3,\n    -0.0050: 4,\n    (1_000): 5,\n    \"a\\n\\t\\r\\u{00E9}\\u{20AC}\\u{1F600}\": 6,\n    '\\u{00E9}': 7,\n    true: 8,\n    false: 9,\n    \"\"\"\n      line1\r\n      \\tline2\n      \"\"\": 10,\n    --7: 11,\n    x: 12\n  }\n  0\nend\n";
        let keys = parse_map_keys(src, 100_000, 100_000);
        assert_eq!(keys.len(), 12);
        assert_eq!(keys[0].as_ref().expect("hex").bytes, b"65280");
        assert_eq!(keys[1].as_ref().expect("bin").bytes, b"41");
        let neg_zero = keys[2].as_ref().expect("neg zero");
        assert_eq!(neg_zero.bytes, b"0");
        assert!(!neg_zero.negative);
        let neg_dec = keys[3].as_ref().expect("neg dec");
        assert_eq!(neg_dec.bytes, b"0.005");
        assert!(neg_dec.negative);
        assert_eq!(keys[4].as_ref().expect("group").bytes, b"1000");
        assert_eq!(
            keys[5].as_ref().expect("escaped text").bytes,
            "a\n\t\r\u{00E9}\u{20AC}\u{1F600}".as_bytes()
        );
        assert_eq!(
            keys[6].as_ref().expect("char").category,
            MapKeyCategory::Char
        );
        assert_eq!(
            keys[7].as_ref().expect("true").category,
            MapKeyCategory::Bool
        );
        assert_eq!(
            keys[8].as_ref().expect("false").category,
            MapKeyCategory::Bool
        );
        assert_eq!(
            keys[9].as_ref().expect("multiline").bytes,
            b"line1\n\tline2"
        );
        let dbl_neg = keys[10].as_ref().expect("double negate");
        assert_eq!(dbl_neg.bytes, b"7");
        assert!(!dbl_neg.negative);
        assert!(!keys[11].as_ref().expect("ident").is_present());
        assert!(keys[0].as_ref().expect("k0").is_present());
        assert!(!MapLiteralKey::none().is_present());
        assert_eq!(
            keys[0]
                .as_ref()
                .expect("k0")
                .cmp_canonical(keys[1].as_ref().expect("k1")),
            std::cmp::Ordering::Greater
        );

        let exhausted = parse_map_keys(src, 4, 4);
        assert!(exhausted.iter().any(Option::is_none));
    }
}
