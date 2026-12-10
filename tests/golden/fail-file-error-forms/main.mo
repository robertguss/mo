module Main

fn show(result: Result(Text, FileError)) : Text
  case result
    Ok(text): "ok #{text}"
    Error(problem): "#{problem}"
  end
end

fn main(console: Console)
  errors = [
    FileError.NotFound(path: "notes/a.md"),
    FileError.NotAllowed(path: "../a.txt"),
    FileError.NotText(path: "photo.jpg"),
    FileError.Failed(path: "logs", reason: "is a folder")
  ]
  for problem in errors
    console.print(problem.to_text)
  end
  console.print(show(Error(FileError.NotAllowed(path: "../x"))))
  console.print("#{[FileError.NotText(path: "p")]}")
end
