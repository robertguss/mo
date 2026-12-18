module FileError

fn to_text(error: FileError) : Text
  case error
    FileError.NotFound(path: path): "not found: #{path}"
    FileError.NotAllowed(path: path): "not allowed: #{path}"
    FileError.NotText(path: path): "not text: #{path}"
    FileError.Failed(reason: reason): reason
  end
end
