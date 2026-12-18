module Path
expose normalize,
join,
parent,
file_name,
stem,
extension,
with_extension,
relative_to,
absolute?,
safe_relative?

fn absolute?(path: Text) : Bool
  path.starts_with?("/")
end

fn parts(path: Text) : List(Text)
  var out = []
  rooted = absolute?(path)
  for part in path.split("/")
    continue if part == "" or part == "."
    if part == ".."
      case out.last
        Some(last):
          if last != ".."
            out = out.pop_last.1
          else
            out = out.append("..")
          end
        None:
          if not rooted
            out = out.append("..")
          end
      end
    else
      out = out.append(part)
    end
  end
  out
end

fn render(rooted: Bool, parts: List(Text)) : Text
  body = parts.join("/")
  if rooted: "/#{body}" else: if body.empty?: "." else: body
end

fn normalize(path: Text) : Text
  promise "normalize is idempotent and preserves rootedness"
    normalize(result) == result and
      result.absolute? == path.absolute? and
      not result.contains?("//")
  end

  render(absolute?(path), parts(path))
end

fn join(path: Text, child: Text) : Text
  promise "joining an absolute child yields the normalized child"
    not child.absolute? or result == normalize(child)
  end

  if child.absolute? or path.empty?
    normalize(child)
  else
    normalize("#{path}/#{child}")
  end
end

fn parent(path: Text) : Option(Text)
  items = parts(path)
  return None if items.empty?
  Some(render(path.absolute?, items.pop_last.1))
end

fn file_name(path: Text) : Option(Text)
  name = try parts(path).last
  if name == "..": None else: Some(name)
end

fn stem(path: Text) : Option(Text)
  name = try file_name(path)
  case name.rsplit_once(".")
    Some((base, _)) if not base.empty?: Some(base)
    else: Some(name)
  end
end

fn extension(path: Text) : Option(Text)
  name = try file_name(path)
  case name.rsplit_once(".")
    Some((base, ext)) if not base.empty?: Some(ext)
    else: None
  end
end

fn with_extension(path: Text, ext: Text) : Option(Text)
  return None if ext.contains?("/") or ext.contains?("\u{0}")
  base = try stem(path)
  prefix = try parent(path)
  name = if ext.empty?: base else: "#{base}.#{ext}"
  Some(join(prefix, name))
end

fn relative_to(path: Text, base: Text) : Option(Text)
  return None if path.absolute? != base.absolute?
  target = parts(path)
  source = parts(base)
  var common = 0
  while target.get(common) == source.get(common) and common < target.size
    common += 1
  end
  remaining = source.drop(common)
  return None if remaining.contains?("..")
  up = remaining.map(fn(_) ".." end)
  Some(render(false, up.concat(target.drop(common))))
end

fn safe_relative?(path: Text) : Bool
  promise "safe relative paths never start with root, NUL, or parent escape"
    not result or (
      not path.absolute? and not path.contains?("\u{0}") and not normalize(path).starts_with?("..")
    )
  end

  not path.absolute? and not path.contains?("\u{0}") and parts(path).first != Some("..")
end

fn relative_round_trip(a: Text, b: Text) : Bool
  promise "relative_to between absolute paths round-trips through join"
    result
  end

  abs_target = "/#{a}"
  abs_base = "/#{b}"
  case relative_to(abs_target, abs_base)
    Some(rel): join(abs_base, rel) == normalize(abs_target)
    None: false
  end
end

test "POSIX lexical paths keep roots and refuse relative escapes"
  assert normalize("//a//b/../../c/") == "/c"
  assert normalize("a/../../b") == "../b"
  assert join("/one", "/other") == "/other"
  assert parent("/one") == Some("/")
  assert parent("/") == None
  assert file_name("dir/file.txt/") == Some("file.txt")
  assert stem(".config") == Some(".config")
  assert extension(".config") == None
  assert with_extension("/a/archive.tar.gz", "xz") == Some("/a/archive.tar.xz")
  assert relative_to("/a/b/file", "/a/c") == Some("../b/file")
  assert relative_to("a", "/a") == None
  assert safe_relative?("a/../b")
  assert not safe_relative?("a/../../b")
end
