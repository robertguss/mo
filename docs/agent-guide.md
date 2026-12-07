# Mo agent quickstart

Start a file with `module Main` using the lowercase `module` keyword. The module name and path must match. Put
exports and imports in `expose` and `use` lines before other declarations.

- Use `mo check FILE` as you edit. `mo check FILE --json` returns diagnostic records with spans and fixes.
- Use `mo check --reuse FILE` to see parameter ownership, constructor allocations, and reuse instructions. Add `--json` for records with source byte spans.
- Use `mo build FILE -o OUT` to package verified bytecode with the Mo VM in a single executable for the current platform. Use `mo test --coverage` to see lines, branches, and functions exercised by promises. Add `--lcov PATH` to export line and branch data.
- Run `mo test FILE` to check examples, promises, and tests. Use `--only` to select a specific observation. Add `--sim` for deterministic VOPR process simulation (`--seed`, `--sim-runs`, `--sim-duplicates`, `--sim-crashes`).
- Use `mo kit list`, `mo kit show NAME`, and `mo kit add NAME [--dir DIR]` to copy audited pure-Mo starter kits (`arvo-auth`, `arvo-web`, `worker-pool`, `mcp-service`) directly into your repo as owned source files. Use `mo check --recipe DIR FILE` to verify a local implementation against a Spec Recipe's capability ceiling (default `allow = []`), required exports, promises, and tests.
- In `mo.toml`, omitting `allow` on a dependency defaults strictly to `allow = []` (pure only); `mo diff` alarms (`capability_widened`) whenever a dependency's capability ceiling expands.
- Use `mo format FILE` before review. `mo fix FILE` applies fixes offered by compiler diagnostics.
- Start `mo lsp` for an editor or `mo mcp` for an agent. Both support type and definition lookup on incomplete code.
- Use `mo doc Text.split` or `mo doc Cli` to look up library signatures. `mo doc --list` lists searchable names.
  The MCP server exposes the same lookup through `mo_doc`. `mo guide --reference` prints the language reference.
- See [Agent operations](agent-operations.md) or run `mo guide operations` for serving, capability
  configuration, live upgrades, trace privacy, and offline recovery.

## Write and check an API

```mo
module Issues
use Http

fn title(network: Network, id: Int) : Result(Text, Http.HttpError)
  asked = Http.get("http://api.example.com/issues/#{id}").header("Accept", "application/json")
  response = try asked.send(network)
  return Error(Http.BadResponse(reason: "status #{response.status}")) if not response.ok?
  document = try response.json
  Ok(document.text_at("title") or "untitled")
end

test "a fake network answers an API call"
  asked = Http.get("http://api.example.com/issues/7").header("Accept", "application/json")
  network = Network.fake(Http.replies([(asked, Http.reply(200, "{\"title\": \"Crash\"}"))]))
  assert title(network, 7) == Ok("Crash")
end
```

## Run a program from the CLI

The program below checks with no errors, runs, and passes its examples and its test.

```mo
module Greet

fn greeting(name: Option(Text)) : Text
  examples
    greeting(Some("Ada")) == "Hello, Ada!"
    greeting(None) == "Hello, world!"
  end

  "Hello, #{name or "world"}!"
end

fn main(args: Args, console: Console)
  console.print(greeting(args.list.first))
end

test "only the first argument is used"
  console = Console.fake()
  main(Args.of(["Ada", "Grace"]), console)
  assert console.printed == ["Hello, Ada!"]
end
```

Declare capabilities as typed parameters. For local tests, pass the corresponding fake
capabilities. Keep a failing input as a test or example so that a repair can be reproduced.

Mo uses parentheses for function arguments and a colon before the result type. A function
or multi-line block closes with `end`. Use `name = value` for a new binding and `var name = value`
when the binding is reassigned. Use dot calls for members and : to introduce a single expression
in an `if` or `case` arm.
