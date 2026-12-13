# Mo agent quickstart

Start a file with `module Main` using the lowercase `module` keyword. The module name and path must match. Put
exports and imports in `expose` and `use` lines before other declarations.

- Use `mo check FILE` as you edit. `mo check FILE --json` returns diagnostic records with spans and fixes.
- Set `entry = "src/main.mo"` under `[package]` in `mo.toml` to run `mo check` and `mo test` from the project or a subdirectory. Set `mo = ">=0.9.5"` there to require a minimum toolchain version.
- Use `mo check --reuse FILE` to see parameter ownership, constructor allocations, and reuse instructions. Add `--json` for records with source byte spans.
- Use `--engine vm|jit` with `mo run`, `mo serve`, `mo build` or `mo bench` to select an execution engine. JIT-enabled builds on x86-64 and AArch64 default to `jit`. Other targets and VM-only builds default to `vm`. A server with `main` and durable actors can serve in the VM while the JIT compiles its initial program. Recording, replay, rewind, statecharts, simulation and coverage always use the VM.
- Use `mo build FILE -o OUT` to package verified bytecode with the Mo VM in a single executable for the current platform. Use `mo test --coverage` to see lines, branches, and functions exercised by promises. Add `--lcov PATH` to export line and branch data.
- Run `mo test FILE` to check examples, promises, tests, and adjacent `*_test.mo` black-box boundary suites (`--black-box` runs boundary suites only). Add `--receipt` for a deterministic Trust Receipt, `--mutants --changed` for Git diff-scoped mutation checks, or `--sim --chaos` for full deterministic VOPR chaos simulation (`--seed`, `--sim-runs`, `--sim-code-swaps`).
- Use `mo test --list` to see check names. `--only` prefers a full name, then matches substrings of names and labels. Create fakes inside a test and pass them to ordinary fixture functions. A promise interrupted by its deadline counts as stopped.
- Use `mo statechart FILE [--view Module.fn] [--to-test PATH]` to explore real `actor` / `durable actor` state graphs, render Mermaid `stateDiagram-v2`, and find shortest `promise` violations. Use `mo bench FILE [FILE_B] [--compare fn_a:fn_b]` for release-only anti-lying benchmarks with alternating `A/B` trials and deterministic VM/heap/RC-reuse counters.
- Use `mo kit list`, `mo kit show NAME`, and `mo kit add NAME... [--dir DIR]` to copy audited pure-Mo starter kits (`arvo-auth`, `arvo-web`, `worker-pool`, `mcp-service`) directly into your repo as owned source files. Use `mo check --recipe DIR FILE` to verify a local implementation against a Spec Recipe's capability ceiling (default `allow = []`), required exports, promises, and tests.
- In `mo.toml`, omitting `allow` on a dependency defaults strictly to `allow = []` (pure only); `mo diff [OLD] NEW [--migrate Module.fn]` alarms with exit code `3` (`spec_deleted`, `spec_relaxed`, `wire_schema_breaking`, `capability_widened`, `public_api_breaking`, `migration_unverified`).
- Qualify filesystem cases such as `EntryKind.Link` and `FileError.NotFound(path: _)` in expressions and patterns. Bare names are available to your own types.
- Create the data directory before `mo serve`. A call returning the actor state as its reply is read-only. Return `(state, reply)` to save a change.
- Check upgrades against a stopped data folder with `mo check FILE --upgrade-from DIR`. If a library change breaks only old test bodies, fix the candidate tests and use `mo serve FILE --data DIR --upgrade` to replay the recorded actor.
- Keep `use UpgradeOld` in a separate migration module. Pass `--migrate-file migrations/v2.mo --migrate V2.migrate` to `mo check FILE --upgrade-from OLD` and `mo push` so ordinary checks and tests can run independently.
- Use `mo format FILE` before review. `mo format --check FILE` reports differences without writing. `mo fix FILE` applies fixes offered by compiler diagnostics.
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
