# Turn a log window into a regression scenario

`m1-eval extract` saves the inputs needed to replay part of a recording. The
result is a [JSON scenario](cli.md#scenario-file). Replay it against a project
without keeping the original log alongside it.

## Try it with synthetic data

Run this example from the `m1-eval` checkout with the binary on your path.
The final check uses Python 3 to compare the output at each tick.

```sh
work=$(mktemp -d) || exit 1
cat > "$work/run.csv" <<'CSV'
time,Root.Demo.Speed,Root.Demo.Gain,Other Channel
s,rpm,ratio,V
0.83,4,,901
1.00,,2.5,902
1.10,8,,903
1.24,6,,904
1.40,99,9,905
CSV

m1-eval extract --log "$work/run.csv" \
  --channel Root.Demo.Speed --channel Root.Demo.Gain \
  --start 1 --end 1.4 --rate-hz 10 \
  --function Demo.Update --out "$work/clip.json"

m1-eval --project tests/fixtures/mini/Project.m1prj \
  --scenario "$work/clip.json" --out "$work/trace.json"

python3 - "$work/trace.json" <<'PY'
import json
import sys

with open(sys.argv[1]) as trace_file:
    trace = json.load(trace_file)
if trace["time"] != [0, 0.1, 0.2, 0.3]:
    sys.exit("Unexpected replay times")
if trace["channels"]["Root.Demo.Output"] != [10, 20, 20, 15]:
    sys.exit("Unexpected output")
PY
```

The script multiplies speed by gain. At the start, speed still holds the
value 4 from 0.83 s. Gain changes to 2.5 at exactly 1 s. The speed change at
1.24 s first affects the 1.30 s tick. The row at 1.40 s falls outside the clip.

| Scenario time (s) | Speed | Gain | `Root.Demo.Output` |
| ---: | ---: | ---: | ---: |
| 0.0 | 4 | 2.5 | 10 |
| 0.1 | 8 | 2.5 | 20 |
| 0.2 | 8 | 2.5 | 20 |
| 0.3 | 6 | 2.5 | 15 |

Select the external inputs the script reads. Leave computed outputs out of the
input list so the project has to produce them.

## Select inputs and timing

- Repeat `--channel` for each exact, case-sensitive log name. Quote names with
  spaces. The extractor does no pattern matching or name translation. A
  missing, blank, repeated or ambiguous selection fails.
- Give `--start` and `--end` in seconds on the log clock. The extractor requires
  `0 <= start < end` and an end no later than the log's last sample. Each input
  needs a value at or before the start. That value becomes the first keyframe
  at zero. Later keyframes keep their relative times up to the exclusive end.
  The extractor rejects non-finite values in the clip.
- Set `--rate-hz` to the replay tick rate. The evaluator holds each keyframe
  until the next one. It rounds duration times rate to the nearest tick count.
  Half ticks round up. At 10 Hz, both `[0, 0.15)` and `[1, 1.15)` run two
  ticks. Choose a positive rate in whole millihertz and a window long enough
  for at least one tick.
- Use `--function NAME` for one function or `--target CHANNEL` for a computed
  channel and its dependencies. Omit both to run the whole project. In that
  mode each scheduled rate must divide the base rate exactly.

The extractor compares sample times with replay ticks on the original log
clock, `start + tick_index / rate_hz`. These times use binary64 precision.
At 100 Hz starting at zero, a change at `0.03` s takes effect on tick 3.
A change at `0.030000000000000002` s first appears on tick 4. If several
ticks round to the same log time, the first of those ticks sees the change.
The file stores only the selected keyframes, even at high replay rates.

Extraction validates the scenario format. Replay resolves project names,
calibration and the schedule. Supply `--config` at replay time if needed.
The clip starts a fresh simulation. It cannot recover pre-window integrator
state, hardware events or unrecorded inputs.

## Log formats and privacy

Use a UTF-8 [time-first CSV](cli.md#csv-log-schema) for project-free
extraction. With `--project`, the command uses the engine's log reader.
Binary `.ld` import needs a build with `--features ld` and a project. Pass
`--project Project.m1prj`, set `M1_PROJECT`, or run below the project root.
The reader processes the full log, so a malformed unselected column can
still prevent extraction.

Choose a new `.json` path for `--out`. The command refuses existing files and
symlinks. On Unix it requests mode `0600` at creation. On other systems use a
directory with private access controls. Success prints nothing.

The file contains the replay settings and the selected inputs in name order.
It omits the source path, original time offset, units, driver, venue and other
channels. The retained names and samples can still identify a run. Review the
file before sharing it and keep replay traces private too.
