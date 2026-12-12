module Main

struct Link
  value: Int
end

enum Lookup
  NotFound
  Found(Link)
end

fn pick(flag: Bool) : Int
  if flag
    return 1
  else
    return 2
  end
  3
end

fn read(value: Lookup) : Int
  case value
    NotFound: return 4
    Found(link): return link.value
  end
  5
end

fn nested(flag: Bool) : Int
  if flag
    case flag
      true: return 6
      false: stop "unreachable"
    end
  else
    return 7
  end
  8
end

test "qualified filesystem cases coexist with local names"
  assert EntryKind.Link != EntryKind.File
  assert FileError.NotFound(path: "x") is FileError.NotFound(path: "x")
  assert read(NotFound) == 4
  assert read(Found(Link(value: 9))) == 9
end

test "all branches exit before the trailing expression"
  assert pick(true) == 1
  assert pick(false) == 2
  assert nested(true) == 6
  assert nested(false) == 7
end
