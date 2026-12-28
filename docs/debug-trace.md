<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Trace an output back to its inputs

Use `--debug-trace` to capture one run for local debugging. This example
runs the synthetic mini project with a scenario that sets `Speed` to 2.

```sh
cat > run.toml <<'TOML'
mode = 'function'
target = 'Demo.Update'
duration_s = 0.03
base_rate_hz = 100.0
[[inputs]]
channel = 'Speed'
const = 2.0
TOML

m1-eval --project tests/fixtures/mini/Project.m1prj \
    --config tests/fixtures/mini/parameters.m1cfg \
    --scenario run.toml --debug-trace --strict-inputs --out trace.json
```

The result is [aligned JSON](cli.md#output) with `debug.version` set to 1.
Each zero-based index in `debug.events` identifies one execution. To explain
an output, start at its last `write` event for a tick and follow `inputs`
backwards. On the mini project's first tick, the result is 5.

| Index | Kind | Name | Value | Inputs |
| --- | --- | --- | --- | --- |
| 0 | read | Root.Demo.Speed | 2 | [] |
| 1 | read | Root.Demo.Gain | 2.5 | [] |
| 2 | expression | * | 5 | [0, 1] |
| 3 | local | scaled | 5 | [2] |
| 4 | read | scaled | 5 | [3] |
| 5 | write | Root.Demo.Output | 5 | [4] |

Each event records the zero-based base `tick`, `phase` (`startup` or
`periodic`), script basename in `script` and a UTF-8 byte range
`[offset, end)` in the decoded script. Use `m1_workspace::decode` on the
source bytes before looking up a range. It removes a leading UTF-8 byte-order
mark and decodes Windows-1252 exports. Startup precedes periodic tick zero.
Repeated calls and expanded statements can have several events at one
location. A skipped statement has no event. A held value may point to a
writer on an earlier tick. An externally seeded value has no script writer.

`decision` events record branch tests. `state` events include static local
writes and the fields of stateful operators after they run. A timer's
`remaining` field stores the absolute deadline while running and a frozen
duration while stopped. Call results carry argument and return-value links.
The links describe values and control flow the evaluator observed. They do
not explain the internals of hardware adapters, calibration lookups or log
override expressions, or prove which input changes would alter an output.

Without `--out`, stdout contains the JSON document. When debugging, use
new paths for `--out` and `--diff`. The CLI refuses to overwrite existing
files and creates owner-only output on Unix. The flag conflicts with
legacy JSON, CSV, static coverage and conformance. The separate execution
coverage report is compatible. Library callers enable `RunOptions.debug_trace`
and read `Trace::debug_events()` or `Trace::to_aligned_json()`.

Tracing retains every event in memory. A long run can produce a large file.
The trace includes script names, channel names and values, including string
literals and calibration values. Keep it private unless cleared for sharing.
