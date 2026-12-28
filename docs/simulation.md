<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Simulate a control loop

Use a synthetic command and feedback path to check how a script responds to
measurement noise, drift or a stuck sensor. The models below use only the
scenario and the evaluator clock. They describe a test bench and carry no
claim of agreement with a vehicle, an ECU or M1 Sim.

Run the checked-in example from the repository root.

```sh
m1-eval --project tests/fixtures/controls-bench/Project.m1prj \
    --scenario tests/fixtures/controls-bench/scenario.toml \
    --strict-inputs --trace-format aligned
```

The script copies a demand of 10 into its command channel. At 100 Hz the
nominal position moves from 0 to 5, 7.5 and 8.75. The observed signal also
includes the configured sensor error. A [virtual serial device](virtual-serial.md#request-and-reply-devices)
replies one tick after each request.

## Actuator feedback

```toml
[[simulation.actuators]]
command = "Root.Bench.Command"
feedback = "Root.Bench.Position"
initial = 0.0
gain = 1.0
offset = 0.0
time_constant_s = 0.01
```

The feedback channel must be a FloatingPoint channel. Its initial value
defaults to zero and is visible to startup and tick zero. Each subsequent
tick observes the prior tick's final numeric command. The simulator computes
`target = command * gain + offset` and advances the position by
`(target - position) * dt / (time_constant_s + dt)`, with `dt` equal to one
base period. The default time constant is zero, so feedback follows the
command with a one-tick delay. Gain defaults to one and offset to zero.
The response uses the actual model position even when a sensor reports a
different value.

A command must have a value before the model can advance. Seed it with
initial state when a slow or conditional writer starts late. Each feedback
channel has one actuator owner. Do not also declare it as an input or
initial state. For a deliberately stuck reading, override it at run time
with `--set-input 'Root.Bench.Position=4.0'`.

## Sensor error

```toml
[[simulation.sensors]]
channel = "Root.Bench.Position"
seed = 7
noise_amplitude = 0.2
drift_per_s = 0.1
bias = -0.02
```

Each sensor takes a fresh FloatingPoint channel value from a scenario input
or actuator. It adds bias, drift times elapsed seconds and a uniform noise
sample in `[-noise_amplitude, noise_amplitude)`. These settings default to
zero. The seed defaults to zero. The generator uses SplitMix64 indexed by
base tick. Different seeds give different streams. Equal seeds share a
stream, and declaration order never changes the samples. Startup and tick
zero share one measurement. Noise amplitude and time constants must be
non-negative. Non-finite settings or generated values fail the run.

Aligned JSON includes a `signal_samples` array. Each entry records the
`tick`, `kind`, `channel`, optional command `source`, model `input` and
generated `value` before overrides or script writes. The final observable
value is in `channels`. For a sensor on an actuator, the two records expose
the nominal position and the measurement separately. Every run starts with
fresh state. These settings apply to scenarios, not counterfactual log replay.
