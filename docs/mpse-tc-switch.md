<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# MPSE, TC, and Switch capability contract

The vendored `m1-typecheck` catalogue target `m1-build-2026-06` records seven
methods from M1 Build help-pane captures. Those captures establish names,
argument families, return families, and short descriptions. They do not contain
the formulas or state rules needed for an internal evaluator implementation.
The [SDK reference vectors](#sdk-reference-vectors) below cover the arithmetic and bank accesses for a specific runtime.
The catalogue's generated `stateful` marker is not behavioral evidence and is
not used to infer any of those missing rules.

All seven methods are therefore adapter-backed. Coverage reports them under
`Adapter-backed`. At runtime, m1-eval validates the captured arity, argument
families, and documented ranges, then offers a normalized `HardwareCall` to an
attached `HardwareAdapter`. The name is historical. This route also carries
capture-only library behavior and does not imply that MPSE is physical
hardware.

The route does not read scenario `[[io]]` values and has no generic typed
fallback. This matters for `Switch.Set`: only the adapter can own its side
effect. If no adapter handles a call, evaluation returns
`UnsupportedBuiltinBehavior` with the missing contract named below.

| Method | Captured signature | Classification | Behavior boundary | Missing internal contract |
| --- | --- | --- | --- | --- |
| `MPSE.PressureRatioFactor` | `(FloatingPoint pr) -> FloatingPoint`; `pr` is documented as 0 to 1 | Adapter-backed, required | Its input is explicit and deterministic, but the computation is unknown | Pressure-ratio equation, constants, choked-flow boundary, and M1 rounding |
| `MPSE.Solve` | `(UnsignedInteger n, FloatingPoint dt, pup, tup, map, mat, taf, mvol, mafp, mafe, mafs, k) -> FloatingPoint` | Adapter-backed, required | Its inputs and time step are explicit, but the update law is unknown | Integration equation, step ordering, unit convention, and Kalman update |
| `MPSE.ThrottleMassFlow` | `(FloatingPoint map, pup, tup, taf) -> FloatingPoint` | Adapter-backed, required | Its inputs are explicit and deterministic, but the computation is unknown | Units, gas constants, throttle-area-factor definition, reverse-flow behavior, and choked-flow boundary |
| `TC.CO` | `() -> FloatingPoint` | Adapter-backed, required | The zero-argument call depends on hidden package or physical state | Bindings for the package channels and calibration used for crossover mass flow |
| `TC.TP` | `(FloatingPoint map, flow) -> FloatingPoint` | Adapter-backed, required | Its direct inputs are explicit, but its calibration and model are hidden | Package bindings, inverse throttle model, and numerical behavior beyond the recorded cases |
| `Switch.Get` | `(Integer idx) -> Integer`; `idx` is documented as 0 to 63 | Adapter-backed, required | The index is explicit, but the persistent bank and external state are hidden | ECU startup/reset lifetime, package integration, and external writers |
| `Switch.Set` | `(Integer idx, Integer val) -> Void`; `idx` is documented as 0 to 63 | Adapter-backed, required | The arguments are explicit, but the persistent bank and side effect are hidden | ECU startup/reset lifetime, package integration, and external writers |

## Adapter boundary

The evaluator converts accepted arguments to the captured M1 family before it
calls the adapter:

- `Integer` becomes signed 32-bit and `UnsignedInteger` becomes unsigned
  32-bit. Cross-signed conversions preserve the 32-bit pattern.
- `FloatingPoint` becomes binary32. The capture-backed conversion evidence
  permits signed and unsigned integer inputs to widen to `FloatingPoint`. It
  does not establish a Fixed Point 7dps conversion for these calls, so the
  evaluator rejects that family.
- `Switch.Get` restores the adapter reply to M1 `Integer`.
- MPSE and TC restore replies to M1 binary32 `FloatingPoint`.
- A handled `Switch.Set` always returns the evaluator's `Bool(true)` Void unit.
  An arbitrary adapter payload never enters script execution.

The adapter receives the canonical receiver, source spelling, exact call site,
normalized arguments, and evaluator time. Successful calls record adapter
provenance in the trace and mark the source-spelled call externally driven.

## SDK reference vectors

The [38 reference values](../tests/sdk-oracle/expected.tsv) come from executing
SDK 01.04.00.0108 code under QEMU's e500v2 PowerPC SPE CPU. The harness calls
the original MPSE and TC objects from `libecu.a` and compiles the original
Switch inline accessors against the archive's shared 64-entry switch bank.
Each output is one hexadecimal 32-bit word. MPSE and TC words are binary32
values. Switch words preserve signed integer bits. The [case definitions](../tests/sdk-oracle/cases.c)
give the inputs and ordering.

- MPSE covers three adjacent binary32 inputs at the pressure-ratio boundary
  (hexadecimal input bits 3f073d79 through 3f073d7b), forward and reverse throttle flow,
  negative area, a change in upstream temperature, a single solve step, zero
  elapsed time, zero gain, four substeps and a subsequent step
  seeded with the first result. At a pressure ratio of exactly one the SDK
  returned a NaN under QEMU. The equal-pressure flow and equal-bank TC cases
  also returned NaNs there. Physical ECU outputs and floating-point exception
  behavior for these boundary cases have not been measured.
- TC runs with ten explicit floating-point package fields and one signed
  throttle count, matching the archived object's debug types. Changing the
  throttle count or relative bank pressures changes the output.
- Switch starts a fresh process, writes indices 0 and 63, reads the bank from
  a second call site and overwrites index 63. ELF startup zeroes the bank in
  this harness. ECU reset persistence and possible external writers require
  separate evidence.

To reproduce the capture, supply the SDK and vendor runtime in the layout
listed in [sdk.sha256](../tests/sdk-oracle/sdk.sha256). The repository contains
the probe, hashes and results. Supply the original libraries and headers
locally. The recorded run used Clang 21.1.8, GNU PowerPC binutils 2.46, and
qemu-ppc 10.2.1 on Linux.

```sh
tests/sdk-oracle/check.sh /path/to/toolchain-target-inputs
```

The check verifies the archived libraries and all SDK headers included by
both compiler invocations against the pinned hashes. It compares every output
word with the recorded result. A separate host-clock test in the same script
checks [debounce transitions](discrete-stateful.md#sdk-debounce-reference).
The QEMU probe calls the vendor SDK directly. It measures SDK outputs for
the supplied inputs, independently of m1-eval. M1 Sim capture
and physical ECU validation remain open. The evaluator still needs a direct
MPSE model, package-state bindings for TC and an explicit lifecycle for
Switch before it can run these cases without an adapter.
