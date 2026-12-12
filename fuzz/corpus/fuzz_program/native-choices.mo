module Main
fn main() : Int
_entry = Entry(name: "a", kind: EntryKind.File).to_text
if FileError.NotFound(path: "a") == FileError.Failed(path: "a", reason: "b"): 1 else: 0
end
