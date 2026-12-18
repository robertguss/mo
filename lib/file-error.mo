module FileError
expose to_text

fn to_text(error: FileError) : Text
  examples
    FileError.NotFound(path: "notes/a.md").to_text == "notes/a.md: no such file"
    FileError.NotAllowed(path: "../a.txt").to_text == "../a.txt: not allowed"
    FileError.NotText(path: "bin/app").to_text == "bin/app: not text"
    FileError.Failed(path: "out.txt", reason: "is a folder").to_text == "out.txt: is a folder"
  end

  case error
    FileError.NotFound(path: path): "#{path}: no such file"
    FileError.NotAllowed(path: path): "#{path}: not allowed"
    FileError.NotText(path: path): "#{path}: not text"
    FileError.Failed(path: path, reason: reason): "#{path}: #{reason}"
  end
end
