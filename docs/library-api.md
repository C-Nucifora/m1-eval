## Supported Rust API

Import `Engine` and its data types from the crate root. Load the project once,
pass each `Scenario` to the engine and inspect the returned `Trace`. Script
errors and missing project inputs are reported as `EvalError`.

```rust
use m1_eval::{Engine, EvalError, Scenario};
use std::path::Path;

fn main() -> Result<(), EvalError> {
    let project = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mini/Project.m1prj");
    let calibration = project.with_file_name("parameters.m1cfg");
    let engine = Engine::load(&project, Some(&calibration))?;
    let scenario = Scenario::from_toml_str(r#"
        mode = "function"
        target = "Root.Demo.Update"
        duration_s = 0.01
        base_rate_hz = 100.0
        [[inputs]]
        channel = "Root.Demo.Speed"
        const = 20.0
    "#)?;
    let trace = engine.run(&scenario)?;
    let output = &trace.channels["Root.Demo.Output"];
    assert_eq!(output[0].m1_scalar()?.as_f64(), 50.0);
    Ok(())
}
```

| Consumer task | Supported interface |
| --- | --- |
| Supply a project, optional calibration file and runtime inputs | `Engine::load`, `Scenario`, `RunMode` and the scenario input types |
| Inspect channel or expression samples and their origins | `Trace`, `Value`, scalar types, call sites, schedule records and hardware, serial and CAN events |
| Inspect scheduling and coverage | `Engine::coverage`, `CoverageReport` and its schedule plan |
| Supply hardware results | Implement `HardwareAdapter::call` using `HardwareCall` and `AdapterReply`, then call `Engine::run_with_adapter` or `Engine::run_counterfactual_with_adapter` |
| Replay logged data | `Engine::load_log`, `Engine::override_channel`, `Engine::run_counterfactual` and `Engine::run_counterfactual_diff`, with `Log`, `Counterfactual` and `Diff` |
| Compare runs with captured expectations | `run_conformance_fixture`, `run_conformance_suite`, their fixture, option, report and error types |

### Migrating low-level callers

The interpreter modules `expr`, `stmt`, `builtins`, `env`, `ident`, `loader`,
`runner` and `summary` are unstable, including their crate-root aliases.
The `CallSite` data used by traces and adapters is supported. Helpers that
accept parser nodes, parsed projects, `Loaded` or interpreter state are
unstable, including `CallSite::of`, `build_schedule_plan` and the
`CoverageReport::analyse*` constructors. The internal trigger map is unstable.
Use the trigger status and schedule plan from the coverage or trace instead.

Replace `load` followed by `runner::run` with `Engine::load` and
`Engine::run`. Use `Scenario` for initial state and IO overrides. Replace
direct builtin dispatch or custom state-store manipulation for hardware with
a `HardwareAdapter`. For expression inspection, run the enclosing function
and read `Trace::exprs` by script name and byte offset. Clients that need to
execute isolated syntax nodes or manipulate individual operator states must
pin the evaluator revision because the engine has no equivalent operation.

### Release notes for 0.6.3

This release documents the supported interface and keeps existing import
paths callable. It adds a crate-root import for `DefaultedInput`. The
visualiser and LSP already use the supported imports. Removing any of the
existing low-level paths requires a breaking release, 0.7.0 or later.
