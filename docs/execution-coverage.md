<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Find untested decisions

Add `--execution-coverage decisions.json` to a scenario or log replay. The
evaluator counts decisions during that run and writes a separate JSON file.
The usual trace and diff keep their formats. Use [`--coverage`](cli.md#flags)
to check which language constructs and builtins the evaluator supports.

## Try a three-tick scenario

Save this as `mode.toml` in the repository root. The synthetic
[report script](../tests/fixtures/enums/Scripts/Demo.Report.m1scr) checks
whether a mode channel equals the enum member with value 2.

```toml
mode = "function"
target = "Demo.Report"
duration_s = 0.03
base_rate_hz = 100.0

[[inputs]]
channel = "Root.Demo.Mode"
series = [[0.0, 0], [0.01, 2]]
```

```sh
m1-eval --project tests/fixtures/enums/Project.m1prj \
  --scenario mode.toml --execution-coverage decisions.json
```

The first tick takes the false path. The next two take the true path. In
`decisions.json`, `covered_outcomes` and `total_outcomes` are both 2. The entry
under `scripts["Demo.Report.m1scr"]` looks like this with LF line endings.

```json
{
  "invocations": 3,
  "decisions": [
    {
      "kind": "ternary",
      "line": 3,
      "column": 42,
      "byte_offset": 206,
      "true_count": 2,
      "false_count": 1
    }
  ]
}
```

Remove the second sample and rerun with a new report path. The true count
drops to zero. The run still succeeds, but only one of the two outcomes is
covered.

## Read the counts

Schema version 1 includes all loaded scripts by basename. An uncalled script
has zero `invocations`, and its decisions still contribute to `total_outcomes`.
Each decision contributes two possible outcomes. Each nonzero counter adds
one to `covered_outcomes`. Both totals are zero for a project without decisions.

| Kind | What the counters measure |
| --- | --- |
| `if` | The condition of an `if` or `else if`, including a false path without an `else`. |
| `is` | Whether a tested `when` clause matched. A match skips later clauses. A list of patterns is one decision. |
| `ternary` | The condition before `?`. |
| `and` | The left operand of `and` or `&&`. False skips the right operand. |
| `or` | The left operand of `or` or `\|\|`. True skips the right operand. |

Decisions are sorted by UTF-8 byte offset in the decoded source, starting at
zero. Lines and columns start at one. Columns count Unicode scalar values.
Each position points to the keyword or operator. Iterations of `expand` share
the original decision's counters. Inline functions count against their own
scripts. A whole-project run includes startup calls.

Log replay counts scripts that actually run. With no overrides, the evaluator
passes through the logged data and all counts are zero. An override expression
can call project functions. Those calls count, while the expression itself
has no project source location.

Use a fresh report path for each run. A failed evaluation produces no report.
The CLI refuses to overwrite an existing report. Keep reports private when
script names or decision locations are sensitive. Coverage measures which
paths ran. Assertions check their results, and [conformance
fixtures](conformance.md) compare the evaluator with independent captures.
