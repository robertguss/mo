# Head-to-head task suite

The 30 task briefs and their inputs, expected results, and reference programs are pinned in SHA256SUMS. Each group has ten tasks covering command-line text and archives, JSON/CSV/SQLite work, or HTTP/MCP, actor behavior, capability scope, and contract changes.

```sh
python3 bench/head-to-head/grade_head_to_head.py --mo target/release/mo
python3 bench/head-to-head/grade_head_to_head.py 11-json-path 30-diff-contract
```

The `golden` field of a task points to its reference and I/O under `tests/golden/`. Where a fixture names an `entry`, that file is the reference program. The run-length task uses the frozen benchmark v0 reference and negative controls. The MCP task grades initialization and tool discovery over stdio. The contract task runs `mo diff` against two pinned modules and requires the old contract to detect the regression.

For a candidate, pass `--submissions FILE` with a JSON object mapping task IDs to argument vectors. Use absolute paths to candidate files. The grader appends the task arguments, feeds the pinned stdin, and checks the specified exit status and output. MCP uses its stdio handshake, and the diff command must accept the two Mo sources and emit the documented JSON. Grade a run-length candidate with `python3 bench/v0/grade.py 01-rle FOLDER`.

Report pass counts by group and record the Mo build and candidate environment. The task fixtures are public examples. These scores measure conformance to the suite. The independent wall time and peak RSS results are in [bench/performance](../performance/README.md).
