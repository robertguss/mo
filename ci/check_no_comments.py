#!/usr/bin/env python3

import re
from pathlib import Path


CHAR = r"'(?:[^'\\\r\n]|\\(?:x[0-9a-fA-F]{2}|u\{[\da-fA-F_]+\}|[^\r\n]))'"
SHEBANG = re.compile(r"#![ \t]*/")
RUST_TOKEN = re.compile(r'\b(?:br|cr|r)(?P<hashes>#{0,255})"|//|/\*|"|' + CHAR)
C_TOKEN = re.compile(r'//|/\*|"|' + CHAR)
BLOCK_MARKER = re.compile(r'/\*|\*/')
QUOTED_MARKER = re.compile(r'\\[\s\S]|"')
MO_TOKEN = re.compile(r'"""|"|#|[{}]|' + CHAR)
MO_TEXT_MARKER = re.compile(r'\\[\s\S]|#\{|"""|"')


def line_end(source, start):
    end = source.find("\n", start)
    return len(source) if end < 0 else end


def rust_block_end(source, start):
    depth = 1
    for match in BLOCK_MARKER.finditer(source, start):
        if match[0] == "*/":
            depth -= 1
            if depth == 0:
                return match.end()
        else:
            depth += 1
    return len(source)


def literal_end(source, start, end_marker):
    end = source.find(end_marker, start)
    return len(source) if end < 0 else end + len(end_marker)


def c_rust_comments(source, rust):
    pattern = RUST_TOKEN if rust else C_TOKEN
    pos = line_end(source, 0) if rust and SHEBANG.match(source) else 0
    while (match := pattern.search(source, pos)) is not None:
        token = match[0]
        pos = match.end()
        if token == "//":
            pos = line_end(source, pos)
            if not rust:
                while pos < len(source) and source[match.end():pos].rstrip("\r").endswith("\\"):
                    pos = line_end(source, pos + 1)
            yield match.start(), pos
        elif token == "/*":
            pos = rust_block_end(source, pos) if rust else literal_end(source, pos, "*/")
            yield match.start(), pos
        elif token == '"':
            pos = next((mark.end() for mark in QUOTED_MARKER.finditer(source, pos)
                        if mark[0] == '"'), len(source))
        elif rust and match["hashes"] is not None:
            pos = literal_end(source, pos, '"' + match["hashes"])


def mo_text(source, pos, triple):
    while (match := MO_TEXT_MARKER.search(source, pos)) is not None:
        pos = match.end()
        token = match[0]
        if token == "#{":
            pos = yield from mo_comments(source, pos, interpolation=True)
        elif token.startswith('"'):
            if not triple:
                return match.start() + 1
            if token == '"""':
                start = source.rfind("\n", 0, match.start()) + 1
                if not source[start:match.start()].strip(" "):
                    return pos
    return len(source)


def mo_comments(source, pos=0, interpolation=False):
    if pos == 0 and SHEBANG.match(source):
        pos = line_end(source, pos)
    braces = 0
    while (match := MO_TOKEN.search(source, pos)) is not None:
        token = match[0]
        pos = match.end()
        if token == "#":
            pos = line_end(source, pos)
            yield match.start(), pos
        elif token.startswith('"'):
            pos = yield from mo_text(source, pos, triple=token == '"""')
        elif interpolation:
            if token == "{":
                braces += 1
            elif token == "}":
                if braces == 0:
                    return pos
                braces -= 1
    return len(source)


def self_check():
    rust = """#! [forbid(unsafe_code)] // attribute
fn show<'a>(x: &'a str) { let a = r##"// /* \"#"##; let b = '\\"'; let c = b'/'; }
 /* one /* nested */ still comment */ // next
"""
    assert [rust[a:b] for a, b in c_rust_comments(rust, True)] == [
        "// attribute", "/* one /* nested */ still comment */", "// next"
    ]
    c = r'''#define VALUE /* /*/ "/* no */ \" //" /* comment */
#define NEXT '\\' // continued \
comment
'''
    assert [c[a:b] for a, b in c_rust_comments(c, False)] == [
        "/* /*/", "/* comment */", "// continued \\\ncomment"
    ]
    mo = r'''#!/usr/bin/env mo
b'#'
"\#{literal} # plain #{"#" + {"key": "#"} # inner
}" # trailing
"""
  # text """ # still text
  #{"#"}
  """
# whole line
'''
    assert [mo[a:b] for a, b in mo_comments(mo)] == ["# inner", "# trailing", "# whole line"]
    assert list(mo_comments("#! comment\nmodule Main\n")) == [(0, 10)]


def main():
    self_check()
    root = Path(__file__).resolve().parent.parent
    found = 0
    files = 0
    for folder, extensions in (("crates", {".rs", ".h", ".def"}), ("lib", {".mo"})):
        for path in sorted((root / folder).rglob("*")):
            suffix = path.suffix
            if suffix not in extensions or not path.is_file():
                continue
            files += 1
            source = path.read_bytes().decode("utf-8")
            spans = mo_comments(source) if suffix == ".mo" else c_rust_comments(source, suffix == ".rs")
            for start, end in spans:
                if (
                    path.relative_to(root).as_posix() == "crates/mo-jit/src/trampoline.rs"
                    and source[start:end].startswith("// SAFETY: ")
                    and not source[source.rfind("\n", 0, start) + 1:start].strip()
                ):
                    continue
                line = source.count("\n", 0, start) + 1
                print(f"{path.relative_to(root)}:{line}: code comment")
                found += 1
    if not found:
        print(f"Comment check passed for {files} files")
    return int(found != 0)


if __name__ == "__main__":
    raise SystemExit(main())
