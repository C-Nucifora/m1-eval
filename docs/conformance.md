<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Conformance fixtures

A conformance fixture replays captured inputs on a fixed tick grid and compares
m1-eval's channel values with an independent result. The file carries the
project paths and SHA-256 hashes needed to reproduce the calculation. Ordinary
CI can therefore run a capture without installing M1 Sim.

The committed fixtures under `tests/fixtures/conformance` are synthetic. They
test the fixture parser and runner, but they are not evidence that m1-eval
matches M1. A fixture counts as M1 Sim evidence only when its provenance says
`kind = "m1-sim"` and its expected values were actually captured from M1 Sim.

## Running fixtures

Pass `--conformance` once per TOML or JSON file. The runner processes files and
steps in command-line order and stops at the first error or output mismatch.

```sh
m1-eval \
  --conformance tests/fixtures/conformance/synthetic-mini.toml \
  --conformance tests/fixtures/conformance/synthetic-initial-state.toml \
  --conformance tests/fixtures/conformance/synthetic-tables.toml
```

Each fixture carries its own project and optional calibration path, so
`--conformance` cannot be combined with `--project`, `--config`, scenario,
counterfactual, trace-output, or coverage flags.

Use the stricter gate when a private or CI-only suite is expected to contain a
real capture:

```sh
m1-eval --conformance /secure/captures/filter.toml \
  --require-m1-sim-capture
```

The same gate is available to integration tests. Set
`M1_EVAL_M1_SIM_FIXTURES` to an operating-system path list:

```sh
M1_EVAL_M1_SIM_FIXTURES=/secure/captures/filter.toml \
  cargo test --test conformance configured_private_m1_sim_fixtures_form_an_optional_gate
```

Do not commit licensed projects, calibrations, logs, or customer data. Keep a
private fixture outside the repository, or reproduce the behavior in a small
project that you are allowed to publish.

## File layout

This shortened TOML example shows the schema. JSON accepts the same fields.

```toml
schema_version = 1
name = "first-order filter capture"
calculation_rate_hz = 100.0

[project]
root = "../filter-project"
project = "Project.m1prj"
config = "Filter.m1cfg"

# Replace each all-zero example with that file's lowercase SHA-256 digest.
[[project.files]]
path = "Project.m1prj"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"

[[project.files]]
path = "Scripts/Filter.Update.m1scr"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"

[[project.files]]
path = "Filter.m1cfg"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"

[provenance]
kind = "m1-sim"
source = "reduced Filter project, capture session FILTER-2026-08-30"
procedure = "docs/conformance.md#capturing-from-m1-sim"
tool_version = "M1 Build and M1 Sim version used for the capture"
captured_at_utc = "2026-08-30T12:00:00Z"
notes = "Optional setup details that affect the result."

[run]
mode = "function" # "function", "cone", or "whole-project"
target = "Filter.Update"

[[initial_state]]
channel = "Root.Filter.Output"
value = { type = "floating-point", value = "0" }

[[steps]]
time_s = 0.0

[[steps.inputs]]
channel = "Root.Filter.Input"
value = { type = "floating-point", value = "1" }

[[steps.expected]]
channel = "Root.Filter.Output"
value = { type = "floating-point", value = "0.095162585" }
tolerance = { type = "floating-point", absolute = "0.000001", relative = "0.000001" }

[[steps]]
time_s = 0.01

[[steps.expected]]
channel = "Root.Filter.Output"
value = { type = "floating-point", value = "0.18126924" }
tolerance = { type = "floating-point", absolute = "0.000001", relative = "0.000001" }
```

`project.files` must be the exact evaluator input set: the project descriptor,
the selected calibration, and every `.m1scr` and `.m1dbc` below the
descriptor's directory. The loader matches script and CAN database
extensions without regard to ASCII case. Older fixtures with DBCs need their hashes added
after checking the files against the original capture.
Project discovery skips Git metadata and directories containing their own
`Project.m1prj` file, regardless of the marker's case. Their scripts and DBCs
belong to a separate project. Both the run and the manifest use this boundary.

Paths in that manifest are normalized relative paths below `project.root`.
Symlinks are rejected because the same fixture must hash the same files on every
machine. When two scripts share a basename, use a project-relative
`Filename` to select the intended script. The manifest still needs hashes
for both files. An ambiguous selection fails the fixture.

Initial-state, input, and expected-output paths must be canonical `Channel`
symbols in the loaded project, not parameters, constants, groups, or functions.
Their wire families must match the channel storage families;
the runner rejects a fixture that would rely on an implicit numeric or enum
conversion at the scenario boundary.

Steps start at zero and include every calculation tick. For step index `i`, the
runner requires `time_s = i / calculation_rate_hz`. An input change is held
until its next change. If an input first changes after step zero, its channel
must have an `initial_state` entry. Initial state is seeded once, before startup
code and the first tick. It is not pinned on later ticks, so scripts can advance
captured counters, accumulators, and state channels. Every step declares the
same expected-channel set, which keeps each captured output dense and aligned
with the tick grid. An expected channel must be evaluator-computed. A channel
that only repeats an input, an initial seed, or another external value is
rejected instead of producing a vacuous conformance pass. Expected channels
must be disjoint from fixture input channels. A run that consults an external
stub or a source without a corresponding fixture declaration is also rejected.

Whole-project fixtures may also declare an exact schedule-execution sequence:

```toml
[[expected_schedule_executions]]
function = "Root.Filter.Update"
base_tick = 0
plan_order = 0
due_position = 0
divisor = 1
```

This optional check compares the runner's recorded schedule trace strictly, in
order. It is useful for synthetic scheduler regressions and future M1 Sim
schedule captures, but a synthetic schedule fixture still does not count as M1
compatibility evidence.

## Virtual hardware fixtures

The optional `can`, `serial` and `simulation` tables use the same fields as
[scenario files](cli.md#scenario-file). Use canonical project paths for
every command, feedback and sensor channel. A fixture that checks a quiet
bus or port must declare it explicitly with `can = { rx = [] }` or
`serial = { rx = [] }` at the top level. A serial device rule also declares
a serial RX source. Other external calls, including generic stubs, still
fail validation. Assert on a script-computed output, since repeating a
modeled feedback channel cannot establish correct script behavior.

```sh
m1-eval --conformance tests/fixtures/conformance/synthetic-can-bench.toml \
        --conformance tests/fixtures/conformance/synthetic-controls-bench.toml
```

The [CAN example](virtual-can.md#arbitration-and-wire-time) expects two
received IDs in priority order and the arrival tick of each frame. The
[controls example](simulation.md) checks a first-order response, a sensor
bias of one, drift of one unit per tick and a one-tick serial reply. Its
nominal positions are 0, 5, 7.5 and 8.75. Applying bias and drift gives
the independently calculated observations 1, 7, 10.5 and 12.75.

These synthetic fixtures test the evaluator models. Neither qualifies as an
M1 Sim capture. Older evaluators reject the additional tables as unknown
fields, so use a release that supports the virtual hardware models.

## Typed values and comparisons

Every value names its M1 family:

| `type` | Fields | Comparison |
| --- | --- | --- |
| `boolean` | `value = true` | Exact |
| `integer` | signed 32-bit `value` | Exact |
| `unsigned-integer` | unsigned 32-bit `value` | Exact |
| `floating-point` | binary32 decimal string in `value` | Declared absolute or relative tolerance |
| `fixed-point-7dps` | signed 32-bit `raw` storage | Declared `raw` tolerance |
| `enum` | `enum_type` and `member` | Exact type and member |
| `string` | `value` | Exact |

Floating-point strings may use `NaN`, `Infinity`, or `-Infinity`. NaN matches
only NaN. Infinity matches only infinity with the same sign. A finite expected
value never matches a non-finite actual value, regardless of tolerance.

For finite floating-point values, the allowed error is:

```text
max(absolute, relative * max(abs(expected), abs(actual)))
```

At least one floating bound must be present. Omitted bounds act as zero.
Fixed-point values compare their signed raw storage and use an integer raw-unit
tolerance. A tolerance on Boolean, integer, unsigned integer, enum, or string
data is an error rather than a silent approximation.

## Capturing from M1 Sim

1. Use a project and calibration you may inspect and share. Reduce it to the
   calculation under test when the original contains private material.
2. Record the exact M1 Build and M1 Sim version, UTC time, project purpose,
   calculation rate, selected function or whole-project schedule, and any setup
   that changes the result.
3. Hash the project descriptor, selected calibration, scripts and CAN databases.
   On systems with `sha256sum`, run it on each manifest file and copy the
   lowercase digest into `project.files`.
4. Reset M1 Sim before the capture so filters, integrals, timers, static locals,
   and other hidden operator state start fresh, like the runner's state store.
   If the calculation needs a warm-up, include those warm-up ticks in the
   fixture. `initial_state` seeds channel storage only; it cannot restore hidden
   operator state from a running session.
5. Set the simulator's initial channel state before tick zero. For each tick,
   apply that step's input changes before executing the calculation, then capture
   expected outputs after the calculation completes. Capture tick zero and every
   following calculation tick at the declared rate. Use M1 Sim's logging or
   export facility from the licensed installation. Do not derive the expected
   column with m1-eval.
6. Preserve the source types. Record signed and unsigned integers without
   widening, Boolean values as Boolean, fixed-point values as signed raw storage,
   and floating-point values as binary32 round-trip decimal strings. Declare
   tolerances from the capture's precision and the behavior under test.
7. Run the fixture without the strict flag first. Resolve hash, schema, or value
   errors. Then run it with `--require-m1-sim-capture`.
8. Review the fixture for private names and values before committing it. If it
   cannot be published, keep it in the private gate described above.

The runner reloads the project and creates a fresh evaluator state for each
fixture, including repeated paths in one suite. A failure reports the first
expected channel that differs, with its step index, time, typed expected value,
tolerance, and typed actual value.

## Synthetic runner fixtures

The committed mini fixture checks calibrated arithmetic, typed floating-point
input, tolerances, and bundle hashes. The typed-value fixture carries Boolean,
signed, unsigned, binary32, fixed-point, enum, and string values through the
full parser, evaluator, and comparator. The initial-state fixture starts two
scheduled counters at non-zero values, asserts the synthetic whole-project
schedule trace, and runs the same fixture twice in one test. It catches state
leakage, accidental per-tick reseeding, and schedule-order regressions.

The table fixture checks one-, two-, and three-dimensional X-fastest layout,
exact breakpoints, interior interpolation, lower and upper boundaries, a
single-site axis, and project-enabled extrapolation. Its values are
hand-derived. See [`table-conformance.md`](table-conformance.md) for the runtime
contract and the separate M1 Sim capture gate.

These files use `kind = "synthetic"` and cannot satisfy
`--require-m1-sim-capture`.

## Independent-reference fixtures

`kind = "independent"` records expected values checked against a named public
standard or separate implementation. This is stronger evidence than a
hand-derived runner fixture, but it is not M1 output and cannot satisfy
`--require-m1-sim-capture`. The committed UnixTime fixture uses POSIX epoch and
Gregorian calendar rules and is differentially checked against the Rust `time`
crate; its M1-specific GPS pivot, leap-second normalization, and timezone
encoding remain documented assumptions pending a genuine M1 Sim capture.
