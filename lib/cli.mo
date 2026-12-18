module Cli
expose Spec,
Parsed(..),
Parse(..),
CliError(..),
spec,
flag,
option,
subcommand,
parse,
help,
value,
value_or_env,
has?

struct Spec
  name: Text
  summary: Text
  options: List(Definition)
  commands: List(Spec)
end

struct Definition
  name: Text
  short: Option(Char)
  metavar: Option(Text)
  summary: Text
end

struct Parsed
  command: List(Text)
  flags: Set(Text)
  options: Map(Text, Text)
  positionals: List(Text)
end

enum Parse
  Arguments(Parsed)
  Help(Text)
end

enum CliError
  UnknownOption(Text)
  MissingValue(Text)
  UnexpectedValue(Text)
end

fn spec(name: Text, summary: Text) : Spec
  Spec(name: name, summary: summary, options: [], commands: [])
end

fn flag(spec: Spec, name: Text, short: Option(Char), summary: Text) : Spec
  add(spec, Definition(name: name, short: short, metavar: None, summary: summary))
end

fn option(spec: Spec, name: Text, short: Option(Char), metavar: Text, summary: Text) : Spec
  add(spec, Definition(name: name, short: short, metavar: Some(metavar), summary: summary))
end

fn add(spec: Spec, option: Definition) : Spec
  var changed = spec
  changed.options = spec.options.append(option)
  changed
end

fn subcommand(spec: Spec, child: Spec) : Spec
  var changed = spec
  changed.commands = spec.commands.append(child)
  changed
end

fn value(args: Parsed, name: Text) : Option(Text)
  args.options.get(name)
end

fn value_or_env(args: Parsed, name: Text, env: Env, key: Text) : Option(Text)
  case value(args, name)
    Some(written): Some(written)
    None: env.get(key)
  end
end

fn has?(args: Parsed, name: Text) : Bool
  args.flags.contains?(name)
end

fn parse(root: Spec, args: List(Text)) : Result(Parse, CliError)
  var current = root
  var parsed = Parsed(command: [], flags: Set.empty, options: {}, positionals: [])
  var index = 0
  while index < args.size
    arg = args.get(index) or stop "CLI argument index"
    index += 1
    if arg == "--"
      parsed.positionals = parsed.positionals.concat(args.drop(index))
      break
    end
    if arg == "--help" or arg == "-h"
      return Ok(Help(render_help(current, [root.name].concat(parsed.command).join(" "))))
    end
    if arg.starts_with?("-") and arg != "-"
      (token, inline) = case arg.split_once("=")
        Some((name, value)): (name, Some(value))
        None: (arg, None)
      end
      definition = try find_option(current, token).to_result(UnknownOption(token))
      case definition.metavar
        None:
          return Error(UnexpectedValue(token)) if inline.some?
          parsed.flags = parsed.flags.add(definition.name)
        Some(_):
          argument = case inline
            Some(value): value
            None:
              next = try args.get(index).to_result(MissingValue(token))
              return Error(MissingValue(token)) if next == "--"
              index += 1
              next
          end
          parsed.options = parsed.options.set(definition.name, argument)
      end
    else if parsed.positionals.empty? and
      current.commands.find(fn(child) child.name == arg end) is Some(child)
      current = child
      parsed.command = parsed.command.append(arg)
    else
      parsed.positionals = parsed.positionals.append(arg)
    end
  end
  Ok(Arguments(parsed))
end

fn find_option(spec: Spec, token: Text) : Option(Definition)
  case token.drop_prefix("--")
    Some(name): spec.options.find(fn(d) d.name == name end)
    None: spec.options.find(fn(d) d.short.map(fn(c) "-#{c}" end) == Some(token) end)
  end
end

fn help(spec: Spec) : Text
  render_help(spec, spec.name)
end

fn parse_double_dash_round_trip(rest: List(Text)) : Bool
  promise "arguments after double-dash are always preserved verbatim as positionals"
    result
  end

  app = spec("demo", "Demo").flag("verbose", Some('v'), "Verbose").option(
    "out",
    Some('o'),
    "FILE",
    "Output"
  )
  case parse(app, ["--"].concat(rest))
    Ok(Arguments(parsed)): parsed.positionals == rest and
      parsed.flags.empty? and
      parsed.options.empty?
    Ok(Help(_)) | Error(_): false
  end
end

fn parse_option_value_round_trip(val: Text) : Bool
  promise "inline and separate option forms both preserve arbitrary option values"
    result
  end

  app = spec("demo", "Demo").option("out", Some('o'), "FILE", "Output")
  inline_ok = case parse(app, ["--out=#{val}"])
    Ok(Arguments(parsed)): parsed.value("out") == Some(val)
    Ok(Help(_)) | Error(_): false
  end
  sep_ok = if val == "--"
    parse(app, ["--out", val]) == Error(MissingValue("--out"))
  else
    case parse(app, ["--out", val])
      Ok(Arguments(parsed)): parsed.value("out") == Some(val)
      Ok(Help(_)) | Error(_): false
    end
  end
  inline_ok and sep_ok
end

fn render_help(spec: Spec, invocation: Text) : Text
  subcommand = if spec.commands.empty?: "" else: " [COMMAND]"
  var lines = ["Usage: #{invocation} [OPTIONS]#{subcommand} [ARGS...]"]
  if not spec.summary.empty?
    lines = lines.concat(["", spec.summary])
  end
  lines = lines.concat(["", "Options:", "  -h, --help  Show this help"])
  for definition in spec.options
    short = definition.short.map(fn(c) "-#{c}, " end) or ""
    value = definition.metavar.map(fn(name) " #{name}" end) or ""
    lines = lines.append("  #{short}--#{definition.name}#{value}  #{definition.summary}")
  end
  if not spec.commands.empty?
    lines = lines.concat(["", "Commands:"])
    for command in spec.commands
      lines = lines.append("  #{command.name}  #{command.summary}")
    end
  end
  "#{lines.join("\n")}\n"
end

test "CLI parses nested commands, short flags, values, and positional arguments"
  push = spec("push", "Push a file").option("output", Some('o'), "FILE", "Output file")
  remote = spec("remote", "Manage remotes").subcommand(push)
  app = spec("demo", "Demo tool").flag("verbose", Some('v'), "Verbose mode").subcommand(remote)
  assert parse(app, ["-v", "remote", "push", "--output=result", "--", "-x"]) is Ok(Arguments(args))
  assert args.command == ["remote", "push"]
  assert args.has?("verbose")
  assert args.value("output") == Some("result")
  assert args.positionals == ["-x"]
  assert parse(app, ["remote", "push", "-o"]) == Error(MissingValue("-o"))
  assert parse(app, ["--verbose=true"]) == Error(UnexpectedValue("--verbose"))
  assert parse(app, ["--unknown"]) == Error(UnknownOption("--unknown"))
  assert parse(app, ["remote", "push", "--help"]) is Ok(Help(text))
  assert text.starts_with?("Usage: demo remote push [OPTIONS] [ARGS...]\n")
  assert text.contains?("  -o, --output FILE  Output file\n")
end
