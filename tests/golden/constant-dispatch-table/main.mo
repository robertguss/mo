module Main

handlers = [("ping", handle_ping), ("pong", handle_pong)]

fn handle_ping(name: Text) : Text
  "ping:#{name}#{footer}"
end

fn handle_pong(name: Text) : Text
  "pong:#{name}#{footer}"
end

footer = "---"

fn main(console: Console)
  for pair in handlers
    console.print("#{pair.0}=#{pair.1("ok")}")
  end
end
