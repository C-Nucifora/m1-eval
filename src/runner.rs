// SPDX-License-Identifier: GPL-3.0-or-later
//! The runners: the deterministic tick loops that drive a [`Scenario`] over a
//! [`Loaded`] project and produce a [`Trace`].
//!
//! Three runners share one core, **rate-gated** tick loop:
//!
//! - **single-function** ([`RunMode::Function`]): one chosen function executes
//!   each tick;
//! - **dependency-cone** ([`RunMode::Cone`]): the target channel's upstream cone
//!   of functions executes each tick, in topological (writer-before-reader) order;
//! - **whole-project** ([`RunMode::WholeProject`]): every periodically-scheduled
//!   function executes at its **own** rate, in dependency-then-rate order using
//!   the documented offline schedule model.
//!
//! The grid advances at `base_rate_hz` (tick step `1 / base_rate_hz`). For the
//! single-function and cone runners every function shares that base rate, so it
//! runs every tick with the base step. For the whole-project runner each function
//! runs only on the base ticks its **rate divisor** (the exact integer
//! `base / rate`; an inexact ratio is rejected) selects and is stepped by its
//! **own** period (`dt = 1 / rate`), so a 50 Hz function on
//! a 100 Hz base runs every other tick and integrates with `dt = 0.02`. Functions
//! not run on a tick hold their last-written channels (zero-order hold). When the
//! whole-project scenario pins no `base_rate_hz`, the base defaults to the least
//! common multiple of the scheduled rates, so every function has an exact integer
//! tick period.
//!
//! The loop, in order, each tick:
//!
//! 1. seeds the value store from the scenario inputs (each resampled at `t`),
//!    then layers the scenario overrides on top — both canonicalised to the
//!    target function's scope so `Speed` and `Root.Demo.Speed` address one key;
//! 2. opens the tick in the trace (extends the time axis);
//! 3. executes each scheduled function whose divisor selects this tick, through
//!    [`crate::stmt::exec_script`];
//! 4. holds any scheduled-write channel a function did not run by repeating its
//!    last value, then records the externally-driven inputs and any other
//!    unrecorded channel values, so each column stays aligned to the time axis.
//!
//! Determinism: the grid and per-function `dt` are fixed, inputs are pure
//! functions of `t`, and there is no wall-clock or RNG — the same scenario always
//! yields the same trace.

use crate::counterfactual::Override;
use crate::env::{Env, StateStore};
use crate::error::EvalError;
use crate::expr::{EvalCtx, EvalRuntime};
use crate::hardware::{EvalTime, HardwareAdapter};
use crate::ident::{Target, classify};
use crate::loader::Loaded;
use crate::log::Log;
use crate::scenario::{InitialValue, InputSeries, IoSeries, RunMode, Scenario};
use crate::schedule::{ScheduleDependency, SchedulePlan, build_schedule_plan};
use crate::stmt::exec_script_with_runtime;
use crate::summary::io_sets;
use crate::trace::{ScheduleExecution, ScheduleInputProvenance, ScheduleInputSource, Trace};
#[cfg(test)]
use crate::value::M1Scalar;
use crate::value::Value;
use m1_typecheck::parsed::ParsedScript;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// One scheduled function: the script that backs it plus its resolved scope.
struct Scheduled<'a> {
    /// The parsed script whose body executes.
    script: &'a ParsedScript,
    /// The enclosing group's canonical path (for group-relative resolution).
    group: Option<String>,
    /// The function symbol's canonical path (for `In.*` and static-local keys).
    fn_symbol: Option<String>,
}

/// Run a scenario against a loaded project, producing a [`Trace`].
///
/// Dispatches on the scenario's [`RunMode`]: a single function or a target
/// channel's dependency cone. Fails loud — an unknown target, an unresolved
/// input, or any evaluation error aborts the run rather than producing a
/// partially-guessed trace.
pub fn run(loaded: &Loaded, scenario: &Scenario) -> Result<Trace, EvalError> {
    run_inner(loaded, scenario, None)
}

/// Run a scenario with a typed external hardware adapter.
///
/// Scenario call-site overrides still win. Calls not handled by `hardware`
/// continue through run-owned virtual CAN/serial, deterministic `System`
/// behavior, documented stubs, and the normal fail-loud boundary.
pub fn run_with_adapter(
    loaded: &Loaded,
    scenario: &Scenario,
    hardware: &mut dyn HardwareAdapter,
) -> Result<Trace, EvalError> {
    run_inner(loaded, scenario, Some(hardware))
}

fn run_inner(
    loaded: &Loaded,
    scenario: &Scenario,
    hardware: Option<&mut dyn HardwareAdapter>,
) -> Result<Trace, EvalError> {
    let mut budget = crate::budget::ExpansionBudget::default();
    crate::syntax::validate_scripts(&loaded.scripts)?;
    if !scenario.duration_s.is_finite()
        || scenario.duration_s < 0.0
        || !scenario.base_rate_hz.is_finite()
        || scenario.base_rate_hz < 0.0
    {
        return Err(EvalError::UnsupportedConstruct {
            kind: "duration_s and base_rate_hz must be finite and non-negative".into(),
            at: 0,
        });
    }
    for entry in scenario.inputs.iter().chain(&scenario.overrides) {
        entry.kind.validate_timeline("input", &entry.channel)?;
    }
    for entry in &scenario.io {
        entry.kind.validate_timeline("io", &entry.call)?;
    }
    match &scenario.mode {
        RunMode::Function(name) => {
            // A single function has no schedule rate of its own; it runs every
            // base tick (divisor 1) with the base `dt`. Wrap it as a rated
            // schedule at the scenario's base rate so the one generalised loop
            // handles all three modes uniformly.
            let base = require_base_rate(scenario)?;
            let scheduled = resolve_function(loaded, name)?;
            let rated = vec![ScheduledRated {
                sched: scheduled,
                rate_hz: base,
            }];
            tick_loop(loaded, scenario, &rated, base, None, hardware, &mut budget)
        }
        RunMode::Cone(target) => {
            let base = require_base_rate(scenario)?;
            let order = build_cone(loaded, target)?;
            let rated: Vec<ScheduledRated> = order
                .into_iter()
                .map(|sched| ScheduledRated {
                    sched,
                    rate_hz: base,
                })
                .collect();
            tick_loop(loaded, scenario, &rated, base, None, hardware, &mut budget)
        }
        RunMode::WholeProject => {
            // Plan every periodic function once, then drive the rate-gated tick
            // loop: each function runs only on the base ticks selected by its
            // rate divisor, with its own period as `dt`.
            let (plan, ordered) = build_whole_project_schedule(loaded)?;
            let base = resolve_base_rate(scenario, &ordered)?;
            tick_loop(
                loaded,
                scenario,
                &ordered,
                base,
                Some(&plan),
                hardware,
                &mut budget,
            )
        }
    }
}

/// The base tick rate for a mode that pins one explicitly (`function`/`cone`).
/// These modes carry no schedule to derive a default from, so a positive
/// `base_rate_hz` is required (the scenario parser already enforces this; this is
/// a defensive belt-and-braces check).
fn require_base_rate(scenario: &Scenario) -> Result<f64, EvalError> {
    if scenario.base_rate_hz.is_finite() && scenario.base_rate_hz > 0.0 {
        Ok(scenario.base_rate_hz)
    } else {
        Err(EvalError::UnsupportedConstruct {
            kind: format!(
                "base_rate_hz must be finite and positive, got {}",
                scenario.base_rate_hz
            ),
            at: 0,
        })
    }
}

/// Resolve the whole-project base tick rate. When the scenario pins a positive
/// `base_rate_hz` it is used verbatim (the tick loop then rejects it unless
/// every scheduled rate divides it exactly); when it is absent (0.0, the "auto"
/// sentinel) the base is the **least common multiple** of the scheduled rates,
/// so every function has an exact integer tick period — e.g. rates {500, 200}
/// yield a 1000 Hz base, never a rounded 2.5-tick period. An empty schedule
/// with no pinned base has no rate to derive — fail loud.
fn resolve_base_rate(scenario: &Scenario, schedule: &[ScheduledRated]) -> Result<f64, EvalError> {
    if scenario.base_rate_hz != 0.0 {
        return require_base_rate(scenario);
    }
    if schedule.is_empty() {
        return Err(EvalError::UnsupportedConstruct {
            kind:
                "whole-project run has no scheduled functions and no base_rate_hz to default from"
                    .to_string(),
            at: 0,
        });
    }
    lcm_rate_hz(schedule.iter().map(|r| r.rate_hz)).ok_or_else(|| EvalError::UnsupportedConstruct {
        kind: "no practical exact common base for the scheduled rates (a rate is not \
               representable in whole millihertz, or the lcm exceeds 1 MHz); pin \
               base_rate_hz to a rate every scheduled rate divides exactly"
            .to_string(),
        at: 0,
    })
}

/// The least common multiple of `rates` as an exact base rate in Hz — the
/// smallest grid every rate divides with an integer tick period. `None` when
/// the iterator is empty, a rate is not representable in whole millihertz, or
/// the lcm exceeds the 1 MHz cap (beyond which the tick grid explodes).
pub(crate) fn lcm_rate_hz(rates: impl IntoIterator<Item = f64>) -> Option<f64> {
    let mut lcm_mhz: u64 = 0;
    for r in rates {
        let mhz = millihertz(r)?;
        lcm_mhz = if lcm_mhz == 0 {
            mhz
        } else {
            (lcm_mhz / gcd(lcm_mhz, mhz)).checked_mul(mhz)?
        };
        if lcm_mhz > 1_000_000_000 {
            return None;
        }
    }
    if lcm_mhz == 0 {
        None
    } else {
        Some(lcm_mhz as f64 / 1000.0)
    }
}

/// A rate as exact integer millihertz, or `None` when it is not representable
/// (non-positive, non-finite, or fractional below 1 mHz). Integer millihertz is
/// the exact arithmetic domain for divisor/LCM computation: project rates are
/// whole Hz in practice, and 1 mHz resolution covers slow event rates without
/// floating-point rounding.
fn millihertz(rate_hz: f64) -> Option<u64> {
    if !rate_hz.is_finite() || rate_hz <= 0.0 {
        return None;
    }
    let m = rate_hz * 1000.0;
    let r = m.round();
    if r >= 1.0 && r < u64::MAX as f64 && (m - r).abs() < 1e-6 {
        Some(r as u64)
    } else {
        None
    }
}

/// Greatest common divisor (Euclid). `gcd(a, 0) = a`.
fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// The exact tick divisor for `rate_hz` on a `base_rate_hz` grid, or an error
/// when the base cannot represent the rate exactly. Replaces the old
/// `round(base/rate)` divisor, which silently ran a 200 Hz function every 3
/// ticks of a 500 Hz base (~166.7 Hz) while handing it dt = 5 ms. A rate
/// faster than the base is rejected by the same exactness rule (its divisor
/// would be fractional below 1), so a base below the fastest scheduled rate
/// fails loud instead of clamping to every-tick.
fn exact_divisor(
    base_rate_hz: f64,
    rate_hz: f64,
    fn_symbol: Option<&str>,
) -> Result<usize, EvalError> {
    let who = fn_symbol.unwrap_or("<function>");
    let (base_mhz, rate_mhz) = match (millihertz(base_rate_hz), millihertz(rate_hz)) {
        (Some(b), Some(r)) => (b, r),
        _ => {
            return Err(EvalError::UnsupportedConstruct {
                kind: format!(
                    "cannot schedule {who}: base {base_rate_hz} Hz / rate {rate_hz} Hz \
                     not representable in whole millihertz"
                ),
                at: 0,
            });
        }
    };
    if base_mhz % rate_mhz != 0 {
        return Err(EvalError::UnsupportedConstruct {
            kind: format!(
                "base_rate_hz {base_rate_hz} Hz cannot schedule {who} at {rate_hz} Hz exactly: \
                 {base_rate_hz}/{rate_hz} is not an integer tick period. Use a base every \
                 scheduled rate divides exactly (e.g. their least common multiple), or omit \
                 base_rate_hz to derive one automatically"
            ),
            at: 0,
        });
    }
    usize::try_from(base_mhz / rate_mhz).map_err(|_| EvalError::UnsupportedConstruct {
        kind: format!("tick divisor for {who} exceeds this platform's range"),
        at: 0,
    })
}

/// One scheduled function together with its resolved periodic execution rate.
/// Startup, helper, unscheduled, and unresolved functions never appear here.
struct ScheduledRated<'a> {
    /// The scheduled function (script + resolved scope).
    sched: Scheduled<'a>,
    /// The function's execution rate in Hz.
    rate_hz: f64,
}

/// Build the whole-project schedule: every periodically scheduled function, in
/// the owned [`SchedulePlan`] order. Dependencies are global across rates. The
/// ready-node tie policy remains documented as assumed because the manuals do
/// not define cross-event order or dependency-conflict tie-breaking.
fn build_whole_project_schedule(
    loaded: &Loaded,
) -> Result<(SchedulePlan, Vec<ScheduledRated<'_>>), EvalError> {
    let plan = build_schedule_plan(loaded)?;
    let scripts_by_function: BTreeMap<String, &ParsedScript> = loaded
        .scripts
        .iter()
        .filter_map(|script| {
            loaded
                .project
                .function_symbol_for_script(&script.name)
                .map(|function| (function, script))
        })
        .collect();
    let mut rated = Vec::new();
    for entry in plan.periodic_entries() {
        let script = scripts_by_function.get(&entry.function).ok_or_else(|| {
            EvalError::UnsupportedConstruct {
                kind: format!(
                    "whole-project schedule: planned function `{}` has no backing script",
                    entry.function
                ),
                at: 0,
            }
        })?;
        rated.push(ScheduledRated {
            sched: scheduled_for(loaded, script),
            rate_hz: entry
                .periodic_rate()
                .expect("periodic plan entry has a periodic rate"),
        });
    }
    Ok((plan, rated))
}

/// Enumerate every periodically-scheduled function with its rate (Task 11).
///
/// For each parsed script, resolve its backing function symbol and effective
/// trigger; keep only periodic functions. The result is sorted by `(rate
/// descending, fn_symbol)` as a deterministic baseline; the dependency layer
/// refines order within each rate group.
#[cfg(test)]
fn enumerate_scheduled(loaded: &Loaded) -> Vec<ScheduledRated<'_>> {
    let mut rated: Vec<ScheduledRated> = loaded
        .scripts
        .iter()
        .filter_map(|script| {
            let fn_symbol = loaded.project.function_symbol_for_script(&script.name)?;
            let rate_hz = loaded.triggers.periodic_rate(&fn_symbol)?;
            Some(ScheduledRated {
                sched: scheduled_for(loaded, script),
                rate_hz,
            })
        })
        .collect();
    // Deterministic baseline: fastest rate first, ties broken by function symbol
    // path (every scheduled function has a `fn_symbol`, so the key is total).
    rated.sort_by(|a, b| {
        b.rate_hz
            .partial_cmp(&a.rate_hz)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.sched.fn_symbol.cmp(&b.sched.fn_symbol))
    });
    rated
}

/// Reorder one ad-hoc rated list by writer-before-reader edges inside each
/// equal-rate group.
///
/// The whole-project periodic runner no longer uses this fallback; it consumes
/// [`SchedulePlan`]. Startup ordering still uses it with a nominal single rate
/// because startup functions are a separate once-only pass.
fn order_by_dependency_then_rate(loaded: &Loaded, rated: &mut Vec<ScheduledRated<'_>>) {
    // Group indices by rate, preserving the fastest-first order of the first
    // appearance of each rate (the input is already rate-sorted descending).
    let mut groups: Vec<(f64, Vec<usize>)> = Vec::new();
    for (i, r) in rated.iter().enumerate() {
        match groups.iter_mut().find(|(rate, _)| *rate == r.rate_hz) {
            Some((_, idxs)) => idxs.push(i),
            None => groups.push((r.rate_hz, vec![i])),
        }
    }

    // Compute the final order of indices: for each equal-rate group, topo-order
    // its members writer-before-reader using only that group's writers, then
    // concatenate the groups fastest-first.
    let mut final_order: Vec<usize> = Vec::with_capacity(rated.len());
    for (_rate, idxs) in &groups {
        // Map each script name in this group to its index, its io sets, and the
        // group-local writer map (channel -> first script that writes it).
        let mut name_to_idx: BTreeMap<String, usize> = BTreeMap::new();
        let mut sets: HashMap<String, crate::summary::IoSets> = HashMap::new();
        let mut writer: HashMap<String, String> = HashMap::new();
        let mut nodes: BTreeSet<String> = BTreeSet::new();
        // Stable per-group ordering by script name for determinism.
        let mut group_names: Vec<(String, usize)> = idxs
            .iter()
            .map(|&i| (rated[i].sched.script.name.clone(), i))
            .collect();
        group_names.sort();
        for (name, i) in &group_names {
            let script = rated[*i].sched.script;
            let group = rated[*i].sched.group.as_deref();
            let io = io_sets(script, &loaded.project, group);
            for w in &io.writes {
                writer.entry(w.clone()).or_insert_with(|| name.clone());
            }
            sets.insert(name.clone(), io);
            name_to_idx.insert(name.clone(), *i);
            nodes.insert(name.clone());
        }

        // Writer→reader edges, restricted to this equal-rate group.
        let mut edges: Vec<(String, String)> = Vec::new();
        for (name, io) in &sets {
            for r in &io.reads {
                if let Some(producer) = writer.get(r)
                    && producer != name
                {
                    edges.push((producer.clone(), name.clone()));
                }
            }
        }

        for name in topo_order(&nodes, &edges) {
            if let Some(&i) = name_to_idx.get(&name) {
                final_order.push(i);
            }
        }
    }

    // Apply `final_order` by draining `rated` into a lookup and re-pushing.
    let mut slots: Vec<Option<ScheduledRated>> = rated.drain(..).map(Some).collect();
    for i in final_order {
        if let Some(r) = slots[i].take() {
            rated.push(r);
        }
    }
}

/// The shared deterministic, **rate-gated** tick loop over an ordered list of
/// rated scheduled functions.
///
/// The grid advances at `base_rate_hz` (tick step `1 / base_rate_hz`). Each
/// scheduled function runs only on the base ticks its **rate divisor** selects —
/// the exact integer `base_rate_hz / rate_hz` (a base that cannot represent a
/// rate exactly is rejected, see [`exact_divisor`]) — and when it runs it is handed its
/// **own** period as `dt = 1 / rate_hz`, the time elapsed since *its* last run,
/// not the base step. So a 50 Hz function on a 100 Hz base runs every other tick
/// and its stateful operators (e.g. `Integral.Normal`) integrate with `dt = 0.02`.
///
/// Functions not run on a given tick leave their last-written channels untouched
/// in the shared [`Env`] — a zero-order hold — so the per-tick trace recording
/// naturally repeats the held value until the function next runs.
///
/// Single-function and cone modes pass a schedule whose `rate_hz == base_rate_hz`
/// (divisor 1, `dt` = the base step), so they fall through this loop unchanged.
fn tick_loop(
    loaded: &Loaded,
    scenario: &Scenario,
    schedule: &[ScheduledRated],
    base_rate_hz: f64,
    schedule_plan: Option<&SchedulePlan>,
    mut hardware: Option<&mut dyn HardwareAdapter>,
    budget: &mut crate::budget::ExpansionBudget,
) -> Result<Trace, EvalError> {
    let ticks = tick_count(scenario.duration_s, base_rate_hz)?;

    // Precompute each function's rate divisor (how many base ticks between runs)
    // and its per-run dt (its own period). Divisors are exact integers — a base
    // that cannot represent a scheduled rate exactly is rejected loudly rather
    // than rounded (the old `round(base/rate)` ran a 200 Hz function at
    // ~166.7 Hz on a 500 Hz base while handing it dt = 5 ms).
    let plans: Vec<RunPlan> = schedule
        .iter()
        .map(|r| {
            let divisor = exact_divisor(base_rate_hz, r.rate_hz, r.sched.fn_symbol.as_deref())?;
            Ok(RunPlan {
                divisor,
                dt: 1.0 / r.rate_hz,
            })
        })
        .collect::<Result<_, EvalError>>()?;
    let mut dependencies_by_reader: BTreeMap<&str, Vec<&ScheduleDependency>> = BTreeMap::new();
    if let Some(plan) = schedule_plan {
        for dependency in &plan.dependencies {
            dependencies_by_reader
                .entry(&dependency.reader)
                .or_default()
                .push(dependency);
        }
    }

    let mut env = Env::new();
    let mut state = StateStore::new();
    let mut trace = Trace::new();
    if let Some(plan) = schedule_plan {
        trace.set_schedule_plan(plan.clone());
    }
    // A virtual serial adapter is run-local state. Repeating the same scenario
    // starts with fresh ports, handles, cursors, and buffers.
    let mut serial = crate::virtual_serial::VirtualSerial::new(&scenario.serial)?;
    let mut can = crate::virtual_can::VirtualCan::new(&loaded.can, &scenario.can)?;

    // Unseeded-channel defaulting is the scenario's EXPLICIT opt-in
    // (`allow_default_inputs = true`, whole-project mode only): an unseeded
    // channel read then falls back to its type-correct startup default, and
    // every substitution is reported on the trace (channel, value, first
    // reader). Strict fail-loud is the baseline in every mode — a missing input
    // aborts the run rather than quietly becoming a guessed number.
    env.default_unseeded_channels =
        matches!(scenario.mode, RunMode::WholeProject) && scenario.allow_default_inputs;

    // The union of every channel the schedule writes, computed once: on a tick a
    // function holds (does not run), we repeat its last value from `env` for these
    // channels so the trace stays a dense grid (zero-order hold). Startup
    // functions' writes are included so their once-written outputs appear (and
    // hold) as trace columns from the first tick.
    let startup = startup_schedule(loaded, scenario);
    let mut scheduled_writes = schedule_writes(loaded, schedule);
    for sched in &startup {
        let io = io_sets(sched.script, &loaded.project, sched.group.as_deref());
        for w in io.writes {
            scheduled_writes.insert(w);
        }
    }

    // Canonicalise each scenario input/override channel once, against the first
    // scheduled function's scope (all scheduled functions share the project; the
    // group only affects relative names, and inputs are normally absolute).
    let scope_group = schedule.first().and_then(|s| s.sched.group.as_deref());
    let scope_fn = schedule.first().and_then(|s| s.sched.fn_symbol.as_deref());
    let inputs = canonicalise(&scenario.inputs, loaded, scope_group, scope_fn);
    let overrides = canonicalise(&scenario.overrides, loaded, scope_group, scope_fn);
    let initial_state =
        canonicalise_initial(&scenario.initial_state, loaded, scope_group, scope_fn);

    // Initial state is a one-time seed. It is present for On-Startup code and
    // the first periodic tick, but unlike a scenario input it is not written
    // back on every tick. Scripts may therefore advance a captured accumulator
    // or counter from this value.
    for (path, initial) in &initial_state {
        let value = crate::expr::coerce_for_channel(path, initial.value.clone(), &loaded.project)?;
        env.set(path.clone(), value);
    }

    // Run every On-Startup function exactly once, before the periodic grid —
    // the ECU's initialisation pass. Inputs/overrides are seeded at t = 0 first
    // so startup code can read scenario-driven channels; writes land in the
    // shared env (no trace tick is open yet) and surface via the zero-order
    // hold from tick 0 on. dt is the base period — startup code has no rate of
    // its own, and its stateful operators see one nominal step.
    // Startup and the first periodic pass share the same tick.
    let tick_budget = *budget;
    let mut startup_written = BTreeSet::new();
    if !startup.is_empty() {
        // Startup has no time-axis row. Capture hardware metadata separately so
        // its provenance survives while startup channel/expression samples do
        // not create columns that are one element ahead of the periodic grid.
        let mut startup_trace = Trace::new();
        for (path, series) in &inputs {
            let value = crate::expr::coerce_for_channel(path, series.sample(0.0), &loaded.project)?;
            env.set(path.clone(), value);
        }
        for (path, series) in &overrides {
            let value = crate::expr::coerce_for_channel(path, series.sample(0.0), &loaded.project)?;
            env.set(path.clone(), value);
        }
        seed_io_overrides(&mut env, &scenario.io, 0.0);
        for sched in &startup {
            let root = sched.script.cst.root();
            let mut ctx = EvalCtx {
                project: &loaded.project,
                calib: &loaded.calib,
                env: &mut env,
                state: &mut state,
                group: sched.group.as_deref(),
                fn_symbol: sched.fn_symbol.as_deref(),
                script_name: &sched.script.name,
                dt: 1.0 / base_rate_hz,
                scripts: &loaded.scripts,
                signature_m1_types: Some(&loaded.signature_m1_types),
                object_rules: Some(&loaded.object_rules),
                depth: 0,
                // A throwaway startup sink captures which assignments actually
                // executed. Their values surface on the real tick-0 trace
                // through the zero-order hold below.
                trace: Some(&mut startup_trace),
            };
            let mut runtime = EvalRuntime {
                time: EvalTime::startup(1.0 / base_rate_hz),
                hardware: match hardware.as_mut() {
                    Some(hardware) => Some(&mut **hardware),
                    None => None,
                },
                serial: crate::expr::SerialRuntime::Shared(&mut serial),
                can: crate::expr::CanRuntime::Shared(&mut can),
                budget: crate::budget::Budget::Shared(&mut *budget),
                source_origin: None,
                evaluation_depth: 0,
            };
            exec_script_with_runtime(&root, &mut ctx, &mut runtime)
                .map_err(|e| e.in_script(&sched.script.name, None))?;
        }
        startup_written.extend(startup_trace.channels.keys().cloned());
        trace.external.extend(startup_trace.external);
        trace.hardware.extend(startup_trace.hardware);
        trace.serial.extend(startup_trace.serial);
        trace.can.extend(startup_trace.can);
    }

    for i in 0..ticks {
        if i != 0 {
            *budget = tick_budget;
        }
        let t = i as f64 / base_rate_hz;

        // 1. Seed inputs (resampled at t), then layer overrides on top. A
        //    numeric value seeded into an enum-typed channel is coerced to the
        //    member with that declared value — the same rule the imperative
        //    channel `.Set` applies — so script comparisons against member
        //    literals see a typed enum, not a bare number.
        for (path, series) in &inputs {
            let value = crate::expr::coerce_for_channel(path, series.sample(t), &loaded.project)?;
            env.set(path.clone(), value);
        }
        for (path, series) in &overrides {
            let value = crate::expr::coerce_for_channel(path, series.sample(t), &loaded.project)?;
            env.set(path.clone(), value);
        }
        // Hardware-call overrides are resampled on the same grid. Keep the
        // scenario's spelling here; dispatch compares it with both the resolved
        // canonical key and the source-spelled key. It then restores the sampled
        // value to the method's declared M1 return family.
        seed_io_overrides(&mut env, &scenario.io, t);

        // 2. Open the tick.
        trace.push_tick(t);

        // 3. Filter the static plan to the exact due set for this tick. Filtering
        //    preserves every dependency order among functions that are due.
        let due_indices: Vec<usize> = plans
            .iter()
            .enumerate()
            .filter_map(|(index, plan)| (i % plan.divisor == 0).then_some(index))
            .collect();
        let due_functions: BTreeSet<String> = due_indices
            .iter()
            .filter_map(|&index| schedule[index].sched.fn_symbol.clone())
            .collect();
        for (due_position, &index) in due_indices.iter().enumerate() {
            let rated = &schedule[index];
            let plan = &plans[index];
            let sched = &rated.sched;
            let function = sched
                .fn_symbol
                .as_deref()
                .unwrap_or(sched.script.name.as_str());
            let execution_inputs = schedule_plan.map_or_else(Vec::new, |_| {
                schedule_input_provenance(
                    dependencies_by_reader
                        .get(function)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                    ScheduleProvenanceCtx {
                        due_functions: &due_functions,
                        trace: &trace,
                        env: &env,
                        inputs: &inputs,
                        overrides: &overrides,
                        initial_state: &initial_state,
                        startup_written: &startup_written,
                    },
                )
            });
            let root = sched.script.cst.root();
            let execution_time = EvalTime::periodic(i as u64, t, 1.0 / base_rate_hz, plan.dt);
            let mut ctx = EvalCtx {
                project: &loaded.project,
                calib: &loaded.calib,
                env: &mut env,
                state: &mut state,
                group: sched.group.as_deref(),
                fn_symbol: sched.fn_symbol.as_deref(),
                script_name: &sched.script.name,
                dt: plan.dt,
                scripts: &loaded.scripts,
                signature_m1_types: Some(&loaded.signature_m1_types),
                object_rules: Some(&loaded.object_rules),
                depth: 0,
                trace: Some(&mut trace),
            };
            let mut runtime = EvalRuntime {
                time: execution_time,
                hardware: match hardware.as_mut() {
                    Some(hardware) => Some(&mut **hardware),
                    None => None,
                },
                serial: crate::expr::SerialRuntime::Shared(&mut serial),
                can: crate::expr::CanRuntime::Shared(&mut can),
                budget: crate::budget::Budget::Shared(&mut *budget),
                source_origin: None,
                evaluation_depth: 0,
            };
            exec_script_with_runtime(&root, &mut ctx, &mut runtime)
                .map_err(|e| e.in_script(&sched.script.name, Some(t)))?;
            if schedule_plan.is_some() {
                trace.record_schedule_execution(ScheduleExecution {
                    function: function.to_string(),
                    plan_order: index,
                    due_position,
                    divisor: plan.divisor,
                    time: execution_time,
                    inputs: execution_inputs,
                });
            }
        }

        // 4. Preserve value provenance before filling scheduled zero-order holds.
        //    A statically known assignment may be conditional and may not have run
        //    on this tick. In that case an input or as-yet-uncomputed initial seed
        //    remains external even though the channel appears in `scheduled_writes`.
        for (path, series) in inputs.iter().chain(overrides.iter()) {
            // Only record if the executor did not already record this channel this
            // tick (assignment targets are recorded by the statement executor).
            let already = trace.has_channel_value_at_current_tick(path);
            if !already {
                let v = env.get(path).cloned().unwrap_or_else(|| series.sample(t));
                trace.record_external_channel(path.clone(), v);
            }
        }
        // Initial state is only external until the evaluator first computes the
        // channel. Later non-running ticks hold that computed value rather than
        // reverting its provenance to the one-time seed.
        for (path, _) in &initial_state {
            if !trace.has_channel_value_at_current_tick(path)
                && let Some(value) = env.get(path).cloned()
            {
                if i == 0 && startup_written.contains(path) {
                    trace.record_channel(path.clone(), value);
                } else if i > 0 && trace.channel_value_at_tick(path, i - 1).is_some() {
                    trace.record_held_channel(path.clone(), value);
                } else {
                    trace.record_external_channel(path.clone(), value);
                }
            }
        }

        // 5. Record any channel a scheduled function *holds* this tick (it did not
        //    run, so the executor wrote nothing) by repeating its current env
        //    value. Two passes keep static scheduled writes and inline callees dense.
        hold_unwritten_channels(&scheduled_writes, &env, &mut trace);
        hold_trace_channels(&env, &mut trace);
    }

    Ok(trace)
}

/// Sample wildcard and exact-site hardware overrides onto the current tick.
fn seed_io_overrides(env: &mut Env, entries: &[IoSeries], t: f64) {
    for entry in entries {
        let value = entry.sample(t);
        match &entry.site {
            Some(site) => env.set_io_override_at(entry.call.clone(), site.clone(), value),
            None => env.set_io_override(entry.call.clone(), value),
        }
    }
}

/// One function's per-tick execution plan: how many base ticks between runs and
/// the per-run time step (its own period).
struct RunPlan {
    /// The exact integer `base_rate_hz / rate_hz` (from [`exact_divisor`]) — the
    /// function runs on every base tick `i` where `i % divisor == 0`.
    divisor: usize,
    /// `1 / rate_hz` — the time since this function's previous run, handed to its
    /// stateful operators so accumulation is rate-correct.
    dt: f64,
}

/// Capture the dependency values visible immediately before one scheduled
/// execution. Actual current-tick channel records win. A continuously seeded
/// scenario value is also current-tick and external. Otherwise the previous
/// trace sample or startup environment value is a held value.
fn schedule_input_provenance(
    dependencies: &[&ScheduleDependency],
    ctx: ScheduleProvenanceCtx<'_>,
) -> Vec<ScheduleInputProvenance> {
    let tick = ctx.trace.time.len().checked_sub(1);
    let mut provenance = Vec::new();
    for dependency in dependencies {
        for channel in &dependency.channels {
            let seeded_now = ctx
                .inputs
                .iter()
                .chain(ctx.overrides.iter())
                .any(|(path, _)| path == channel);
            let (source, external) = if ctx.trace.has_channel_value_at_current_tick(channel) {
                let tick = tick.expect("an open tick has a current channel value");
                (
                    ScheduleInputSource::CurrentTick,
                    ctx.trace.channel_is_external_at_tick(channel, tick),
                )
            } else if seeded_now {
                (ScheduleInputSource::CurrentTick, true)
            } else if tick == Some(0) && ctx.initial_state.iter().any(|(path, _)| path == channel) {
                (
                    ScheduleInputSource::Held,
                    !ctx.startup_written.contains(channel),
                )
            } else if tick == Some(0) && ctx.startup_written.contains(channel) {
                (ScheduleInputSource::Held, false)
            } else if let Some(previous_tick) = tick.and_then(|tick| tick.checked_sub(1)) {
                if ctx
                    .trace
                    .channel_value_at_tick(channel, previous_tick)
                    .is_some()
                {
                    (
                        ScheduleInputSource::Held,
                        ctx.trace
                            .channel_is_external_at_tick(channel, previous_tick),
                    )
                } else if ctx.env.get(channel).is_some() {
                    (ScheduleInputSource::Held, ctx.trace.is_external(channel))
                } else {
                    (ScheduleInputSource::Unavailable, false)
                }
            } else if ctx.env.get(channel).is_some() {
                (ScheduleInputSource::Held, ctx.trace.is_external(channel))
            } else {
                (ScheduleInputSource::Unavailable, false)
            };
            provenance.push(ScheduleInputProvenance {
                writer: dependency.writer.clone(),
                channel: channel.clone(),
                writer_due: ctx.due_functions.contains(&dependency.writer),
                source,
                external,
            });
        }
    }
    provenance
}

struct ScheduleProvenanceCtx<'a> {
    due_functions: &'a BTreeSet<String>,
    trace: &'a Trace,
    env: &'a Env,
    inputs: &'a [(String, &'a InputSeries)],
    overrides: &'a [(String, &'a InputSeries)],
    initial_state: &'a [(String, &'a InitialValue)],
    startup_written: &'a BTreeSet<String>,
}

/// The On-Startup functions to run once before the periodic loop, in
/// writer-before-reader order — whole-project mode only (function/cone modes
/// pin a single explicit target and model no initialisation pass). Each resolved
/// startup entry is matched back to its parsed script; ordering
/// reuses the same single-group topological machinery as the periodic schedule
/// with a nominal rate that is stripped after ordering.
fn startup_schedule<'a>(loaded: &'a Loaded, scenario: &Scenario) -> Vec<Scheduled<'a>> {
    if !matches!(scenario.mode, RunMode::WholeProject) {
        return Vec::new();
    }
    let mut rated: Vec<ScheduledRated> = loaded
        .scripts
        .iter()
        .filter_map(|script| {
            let fn_symbol = loaded.project.function_symbol_for_script(&script.name)?;
            if !matches!(
                loaded.triggers.get(&fn_symbol),
                Some(crate::triggers::TriggerStatus::Startup)
            ) {
                return None;
            }
            Some(ScheduledRated {
                sched: scheduled_for(loaded, script),
                rate_hz: 1.0,
            })
        })
        .collect();
    order_by_dependency_then_rate(loaded, &mut rated);
    rated.into_iter().map(|r| r.sched).collect()
}

/// The union of every channel any scheduled function writes (canonical paths),
/// from each function's [`io_sets`]. Used to hold a function's output at its last
/// value on the base ticks it does not run (zero-order hold).
fn schedule_writes(loaded: &Loaded, schedule: &[ScheduledRated]) -> BTreeSet<String> {
    let mut writes = BTreeSet::new();
    for rated in schedule {
        let io = io_sets(
            rated.sched.script,
            &loaded.project,
            rated.sched.group.as_deref(),
        );
        for w in io.writes {
            writes.insert(w);
        }
    }
    writes
}

/// For each scheduled-write channel not already recorded this tick (because the
/// owning function held rather than ran), repeat its current `env` value so the
/// trace column stays aligned to the time axis. A channel with no env value yet
/// (never written) is skipped — it simply has no column until first written.
fn hold_unwritten_channels(writes: &BTreeSet<String>, env: &Env, trace: &mut Trace) {
    for path in writes {
        let already = trace.has_channel_value_at_current_tick(path);
        if already {
            continue;
        }
        if let Some(v) = env.get(path).cloned() {
            trace.record_held_channel(path.clone(), v);
        }
    }
}

/// Zero-order-hold every channel that already has a trace column but was not
/// updated this tick, repeating its current `env` value. Unlike
/// [`hold_unwritten_channels`] (the static scheduled-write set), this holds
/// channels written only by *inline* user-function callees — whose backing
/// functions carry no schedule rate, so they are not in the static set — once they
/// have first appeared, keeping every column dense over the tick grid.
fn hold_trace_channels(env: &Env, trace: &mut Trace) {
    // Collect the lagging channels first to avoid borrowing `trace.channels` while
    // recording into it.
    let lagging: Vec<String> = trace
        .channels
        .iter()
        .filter(|(path, _)| !trace.has_channel_value_at_current_tick(path))
        .map(|(path, _)| path.clone())
        .collect();
    for path in lagging {
        if let Some(v) = env.get(&path).cloned() {
            trace.record_held_channel(path, v);
        }
    }
}

/// Maximum trace grid size for one offline run, not an M1 language limit.
const MAX_TICKS: usize = 1_000_000;

/// Count the actual grid instants in `[0, duration_s)` without rounding away
/// partial intervals or casting an unbounded floating-point product.
fn tick_count(duration_s: f64, base_rate_hz: f64) -> Result<usize, EvalError> {
    if !duration_s.is_finite()
        || duration_s < 0.0
        || !base_rate_hz.is_finite()
        || base_rate_hz <= 0.0
    {
        return Err(EvalError::UnsupportedConstruct {
            kind: "duration must be finite and non-negative; rate must be finite and positive"
                .into(),
            at: 0,
        });
    }
    if MAX_TICKS as f64 / base_rate_hz < duration_s {
        return Err(EvalError::UnsupportedConstruct {
            kind: format!("run exceeds {MAX_TICKS} ticks"),
            at: 0,
        });
    }
    let (mut lo, mut hi) = (0, MAX_TICKS);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if (mid as f64) / base_rate_hz < duration_s {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// Canonicalise each scenario [`InputSeries`] channel to its project-symbol path
/// so `Speed` and `Root.Demo.Speed` seed the same value-store key. A channel that
/// does not resolve to a project symbol is kept verbatim, so nothing is silently
/// dropped.
fn canonicalise<'a>(
    series: &'a [InputSeries],
    loaded: &Loaded,
    group: Option<&str>,
    fn_symbol: Option<&str>,
) -> Vec<(String, &'a InputSeries)> {
    let no_locals = HashMap::new();
    series
        .iter()
        .map(|s| {
            let canon = canonical_channel(&s.channel, loaded, group, fn_symbol, &no_locals);
            (canon, s)
        })
        .collect()
}

/// Canonicalise one-time initial-state entries with the same path rules used by
/// continuously-driven inputs.
fn canonicalise_initial<'a>(
    values: &'a [InitialValue],
    loaded: &Loaded,
    group: Option<&str>,
    fn_symbol: Option<&str>,
) -> Vec<(String, &'a InitialValue)> {
    let no_locals = HashMap::new();
    values
        .iter()
        .map(|value| {
            let canon = canonical_channel(&value.channel, loaded, group, fn_symbol, &no_locals);
            (canon, value)
        })
        .collect()
}

fn canonical_channel(
    channel: &str,
    loaded: &Loaded,
    group: Option<&str>,
    fn_symbol: Option<&str>,
    no_locals: &HashMap<String, Value>,
) -> String {
    match classify(channel, group, fn_symbol, &loaded.project, no_locals) {
        Target::Symbol(path) => path,
        _ => channel.to_string(),
    }
}

/// Resolve a function-mode target name to its scheduled function. The name may be
/// a script basename (`Demo.Update.m1scr`), the `Foo.Update` stem, or the
/// canonical `Root.Foo.Update` symbol path.
fn resolve_function<'a>(loaded: &'a Loaded, name: &str) -> Result<Scheduled<'a>, EvalError> {
    // First try an exact script-basename match.
    let script = loaded
        .scripts
        .iter()
        .find(|s| s.name == name)
        // Then a `<stem>.m1scr` match (so `Demo.Update` finds `Demo.Update.m1scr`).
        .or_else(|| {
            let target = format!("{name}.m1scr");
            loaded.scripts.iter().find(|s| s.name == target)
        })
        // Resolve the function symbol independently of its script filename.
        .or_else(|| {
            let name = name.strip_prefix("Root.").unwrap_or(name);
            loaded.scripts.iter().find(|script| {
                loaded
                    .project
                    .function_symbol_for_script(&script.name)
                    .is_some_and(|symbol| symbol.strip_prefix("Root.").unwrap_or(&symbol) == name)
            })
        })
        .ok_or_else(|| EvalError::UnresolvedSymbol {
            name: format!("function {name:?} (no backing script found)"),
        })?;

    Ok(scheduled_for(loaded, script))
}

/// Build a [`Scheduled`] for a script: resolve its group and function symbol from
/// the project by the script's file name.
fn scheduled_for<'a>(loaded: &'a Loaded, script: &'a ParsedScript) -> Scheduled<'a> {
    let group = loaded.project.group_for_script(&script.name);
    let fn_symbol = loaded.project.function_symbol_for_script(&script.name);
    Scheduled {
        script,
        group,
        fn_symbol,
    }
}

/// Build the dependency cone for a target channel: the set of functions needed to
/// compute it, in topological (writer-before-reader) order.
///
/// The writer map (`channel -> function script name`) comes from each script's
/// [`io_sets`] writes. Starting from the target channel, we walk upstream: the
/// function that writes the target, then the functions that write *that*
/// function's reads, transitively. The needed functions are then topologically
/// ordered so a writer runs before any reader of its output. A dependency cycle
/// (a writes b, b writes a) cannot be ordered cleanly; we then fall back to the
/// discovery order (and the run still proceeds — fail-soft on ordering only, not
/// on values).
fn build_cone<'a>(loaded: &'a Loaded, target: &str) -> Result<Vec<Scheduled<'a>>, EvalError> {
    // Canonicalise the target channel against the project (no scope: absolute).
    let no_locals = HashMap::new();
    let target_canon = match classify(target, None, None, &loaded.project, &no_locals) {
        Target::Symbol(p) => p,
        _ => target.to_string(),
    };

    // Per-script io sets, plus the writer map: channel -> script that writes it.
    // A script's group is resolved for relative-name canonicalisation.
    let mut sets: HashMap<String, crate::summary::IoSets> = HashMap::new();
    let mut writer: HashMap<String, String> = HashMap::new();
    for script in &loaded.scripts {
        let group = loaded.project.group_for_script(&script.name);
        let io = io_sets(script, &loaded.project, group.as_deref());
        for w in &io.writes {
            // First writer wins for determinism; scripts are in sorted order.
            writer
                .entry(w.clone())
                .or_insert_with(|| script.name.clone());
        }
        sets.insert(script.name.clone(), io);
    }

    // No in-project writer for the target: it is an external/leaf channel. There
    // is nothing to schedule — fail loud so the user knows the target is not a
    // computed channel in this project.
    let Some(root_writer) = writer.get(&target_canon).cloned() else {
        return Err(EvalError::UnresolvedSymbol {
            name: format!("no function writes target channel {target_canon:?}"),
        });
    };

    // Walk upstream from the root writer, collecting the needed scripts and the
    // dependency edges (dependency -> dependent) for the topological sort.
    let mut needed: BTreeSet<String> = BTreeSet::new();
    let mut edges: Vec<(String, String)> = Vec::new();
    let mut stack = vec![root_writer.clone()];
    while let Some(script_name) = stack.pop() {
        if !needed.insert(script_name.clone()) {
            continue;
        }
        let Some(io) = sets.get(&script_name) else {
            continue;
        };
        for r in &io.reads {
            if let Some(producer) = writer.get(r)
                && producer != &script_name
            {
                // producer must run before script_name.
                edges.push((producer.clone(), script_name.clone()));
                stack.push(producer.clone());
            }
        }
    }

    let ordered = topo_order(&needed, &edges);
    Ok(ordered
        .iter()
        .filter_map(|name| loaded.scripts.iter().find(|s| &s.name == name))
        .map(|s| scheduled_for(loaded, s))
        .collect())
}

/// Build the **downstream** dependency cone for a set of override channels: the
/// set of functions that must be recomputed when those channels change, in
/// topological (writer-before-reader) order.
///
/// This is the forward mirror of [`build_cone`]. Where `build_cone` walks the
/// writer map *backward* (target channel → its writer → that writer's reads →
/// their writers, transitively) to gather everything needed to *produce* a
/// channel, `build_downstream_cone` walks *forward*: from each override channel,
/// find every function that **reads** it; each such function's **writes** are now
/// dirty, so every function reading *those* channels must recompute too,
/// transitively. The same [`io_sets`] and [`topo_order`] are reused — opposite
/// direction.
///
/// Fail loud when **no** function reads any override channel: there is nothing
/// downstream to recompute, so the override would have no effect. That is a user
/// error worth surfacing rather than silently returning an empty schedule.
///
/// Consumed by [`run_counterfactual`] (the headline counterfactual runner).
fn build_downstream_cone<'a>(
    loaded: &'a Loaded,
    overrides: &[String],
) -> Result<Vec<Scheduled<'a>>, EvalError> {
    // Canonicalise each override channel against the project (no scope: absolute).
    let no_locals = HashMap::new();
    let override_canon: BTreeSet<String> = overrides
        .iter()
        .map(
            |ch| match classify(ch, None, None, &loaded.project, &no_locals) {
                Target::Symbol(p) => p,
                _ => ch.clone(),
            },
        )
        .collect();

    // Per-script io sets, plus two indices over the writer/reader relation:
    //   writer:  channel -> the script that writes it (first writer wins, for
    //            determinism — scripts are iterated in sorted order);
    //   readers: channel -> every script that reads it (the forward edge we walk).
    let mut sets: HashMap<String, crate::summary::IoSets> = HashMap::new();
    let mut writer: HashMap<String, String> = HashMap::new();
    let mut readers: HashMap<String, Vec<String>> = HashMap::new();
    for script in &loaded.scripts {
        let group = loaded.project.group_for_script(&script.name);
        let io = io_sets(script, &loaded.project, group.as_deref());
        for w in &io.writes {
            writer
                .entry(w.clone())
                .or_insert_with(|| script.name.clone());
        }
        for r in &io.reads {
            readers
                .entry(r.clone())
                .or_default()
                .push(script.name.clone());
        }
        sets.insert(script.name.clone(), io);
    }

    // Seed the work-stack with every function that reads any override channel —
    // the first generation of the forward walk. If none read any override channel
    // there is nothing downstream to recompute: fail loud.
    let mut stack: Vec<String> = Vec::new();
    for ch in &override_canon {
        if let Some(rs) = readers.get(ch) {
            stack.extend(rs.iter().cloned());
        }
    }
    if stack.is_empty() {
        let chans: Vec<&str> = override_canon.iter().map(String::as_str).collect();
        return Err(EvalError::UnresolvedSymbol {
            name: format!("no function reads override channel(s) {chans:?}"),
        });
    }

    // Walk forward, collecting the dirty function set and the dependency edges
    // (writer -> reader) for the topological sort. For each dirty function, every
    // channel it writes is now dirty, so every reader of those channels joins the
    // cone — transitively. We deliberately do NOT cross the override channels
    // themselves: a function that writes an overridden channel is *not* pulled in
    // (its output is being replaced), only readers downstream of the override.
    let mut needed: BTreeSet<String> = BTreeSet::new();
    let mut edges: Vec<(String, String)> = Vec::new();
    while let Some(script_name) = stack.pop() {
        if !needed.insert(script_name.clone()) {
            continue;
        }
        let Some(io) = sets.get(&script_name) else {
            continue;
        };
        for w in &io.writes {
            // The override channels are ground truth; do not chase readers through
            // a channel that is itself being overridden (its writer was excluded).
            if override_canon.contains(w) {
                continue;
            }
            if let Some(rs) = readers.get(w) {
                for reader in rs {
                    if reader != &script_name {
                        // script_name (writes w) must run before reader (reads w).
                        edges.push((script_name.clone(), reader.clone()));
                        stack.push(reader.clone());
                    }
                }
            }
        }
    }

    let ordered = topo_order(&needed, &edges);
    Ok(ordered
        .iter()
        .filter_map(|name| loaded.scripts.iter().find(|s| &s.name == name))
        .map(|s| scheduled_for(loaded, s))
        .collect())
}

// ---- P3-B Task 6: counterfactual replay (log ground truth + cone recompute) ----

/// How a counterfactual run is gridded: the base tick rate and the duration.
///
/// `duration_s == 0.0` is the "auto" sentinel — the run then spans the log's own
/// `duration_s` (its latest keyframe time). The base rate must be positive; a
/// counterfactual has no schedule to derive a default from.
pub struct CounterfactualCfg {
    /// Base tick rate in Hz; the tick step is `dt = 1 / base_rate_hz`.
    pub base_rate_hz: f64,
    /// Total run duration in seconds. `0.0` means "use the log's duration".
    pub duration_s: f64,
}

/// Replay a recorded [`Log`] as ground truth, applying `overrides` and recomputing
/// only the **downstream cone** of the overridden channels.
///
/// The model (the headline Phase-3 feature): every logged channel is held at its
/// logged value (zero-order hold) each tick — that is the ground truth. The user
/// then replaces one or more channels with an [`Override`]; only the functions
/// **downstream** of those channels (their forward dependency cone, from
/// `build_downstream_cone`) recompute, so the override propagates while every
/// non-cone channel stays at its logged value. The result is a normal [`Trace`].
///
/// **Source precedence (lowest to highest): calibration < log < override.** A
/// calibration value seeds a tunable; the log overwrites any logged channel with
/// its recorded value; an override overwrites the channel it targets last of all.
/// Within a tick the order is: seed every logged channel from the log, then layer
/// the overrides (a constant directly; an expression evaluated against the
/// just-seeded *logged* snapshot, so `CH = CH * 1.05` reads the logged `CH`),
/// then run only the cone functions in writer-before-reader order.
///
/// Determinism: the grid and per-tick `dt` are fixed, the log is a pure function
/// of `t` (zero-order hold), and there is no wall-clock or RNG — the same log and
/// the same overrides always yield the same trace.
///
/// Fails loud: a positive base rate is required; an override whose channel has no
/// in-project reader has nothing to recompute (propagated from
/// `build_downstream_cone`); an unparsable or non-numeric expression override
/// surfaces its evaluation error.
pub fn run_counterfactual(
    loaded: &Loaded,
    log: &Log,
    overrides: &[Override],
    cfg: &CounterfactualCfg,
) -> Result<Trace, EvalError> {
    let mut budget = crate::budget::ExpansionBudget::default();
    run_counterfactual_inner(loaded, log, overrides, cfg, None, &mut budget)
}

/// Replay a counterfactual run with a typed external hardware adapter.
pub fn run_counterfactual_with_adapter(
    loaded: &Loaded,
    log: &Log,
    overrides: &[Override],
    cfg: &CounterfactualCfg,
    hardware: &mut dyn HardwareAdapter,
) -> Result<Trace, EvalError> {
    let mut budget = crate::budget::ExpansionBudget::default();
    run_counterfactual_inner(loaded, log, overrides, cfg, Some(hardware), &mut budget)
}

fn run_counterfactual_inner(
    loaded: &Loaded,
    log: &Log,
    overrides: &[Override],
    cfg: &CounterfactualCfg,
    mut hardware: Option<&mut dyn HardwareAdapter>,
    budget: &mut crate::budget::ExpansionBudget,
) -> Result<Trace, EvalError> {
    crate::syntax::validate_scripts(&loaded.scripts)?;
    for entry in &log.channels {
        entry
            .kind
            .validate_timeline("log channel", &entry.channel)?;
    }
    if !cfg.base_rate_hz.is_finite() || cfg.base_rate_hz <= 0.0 {
        return Err(EvalError::UnsupportedConstruct {
            kind: format!(
                "counterfactual base_rate_hz must be finite and positive, got {}",
                cfg.base_rate_hz
            ),
            at: 0,
        });
    }
    if !cfg.duration_s.is_finite() || cfg.duration_s < 0.0 {
        return Err(EvalError::UnsupportedConstruct {
            kind: format!(
                "counterfactual duration_s must be finite and non-negative, got {}",
                cfg.duration_s
            ),
            at: 0,
        });
    }
    let base_rate_hz = cfg.base_rate_hz;
    let duration_s = if cfg.duration_s > 0.0 {
        cfg.duration_s
    } else {
        log.duration_s()
    };

    let ticks = tick_count(duration_s, base_rate_hz)?;

    // Build the downstream cone of the override channels: the only functions that
    // recompute. Fails loud when a (non-empty) override targets a channel no
    // function reads. With NO overrides, however, there is nothing to recompute:
    // the cone is empty and the tick loop reproduces the log verbatim — the
    // documented no-op invariant (`--log` with no `--override`). Guard the empty
    // case so `build_downstream_cone`'s empty-seed fail-loud is reserved for a real
    // no-reader override.
    let override_channels: Vec<String> =
        overrides.iter().map(|o| o.channel().to_string()).collect();
    let cone = if override_channels.is_empty() {
        Vec::new()
    } else {
        build_downstream_cone(loaded, &override_channels)?
    };

    // Canonicalise the log series and each override channel against the project
    // scope (the cone's first function), so `Sensor` and `Root.CF.Sensor` address
    // one value-store key — the same canonicalisation the tick loop applies.
    let scope_group = cone.first().and_then(|s| s.group.as_deref());
    let scope_fn = cone.first().and_then(|s| s.fn_symbol.as_deref());
    let log_inputs = canonicalise(&log.channels, loaded, scope_group, scope_fn);
    let prepared = prepare_overrides(overrides, loaded, scope_group, scope_fn)?;

    // The union of channels the cone writes, so a cone function that does not run
    // on a tick holds its last value (zero-order hold) — reusing the schedule-write
    // hold machinery the tick loop already relies on.
    //
    // Each cone function keeps its resolved project rate: a 10 Hz state machine
    // in the cone runs every 10th tick of
    // a 100 Hz replay with dt = 0.1 s, exactly as scheduled on the ECU — not
    // once per base tick, which over-ran slow filters/integrators/debounce
    // logic 10x. A function without a resolvable periodic rate (no trigger)
    // falls back to the base rate, preserving the pre-rate behaviour for
    // untriggered fixtures.
    let rated: Vec<ScheduledRated> = cone
        .into_iter()
        .map(|sched| {
            let rate_hz = sched
                .fn_symbol
                .as_deref()
                .and_then(|function| loaded.triggers.periodic_rate(function))
                .unwrap_or(base_rate_hz);
            ScheduledRated { sched, rate_hz }
        })
        .collect();
    let scheduled_writes = schedule_writes(loaded, &rated);

    // Exact per-function divisors and dt on the replay grid — the same exactness
    // rule as the whole-project scheduler: a base that cannot represent a cone
    // rate exactly is rejected loudly rather than rounded.
    let plans: Vec<RunPlan> = rated
        .iter()
        .map(|r| {
            let divisor = exact_divisor(base_rate_hz, r.rate_hz, r.sched.fn_symbol.as_deref())?;
            Ok(RunPlan {
                divisor,
                dt: 1.0 / r.rate_hz,
            })
        })
        .collect::<Result<_, EvalError>>()?;

    let mut env = Env::new();
    let mut state = StateStore::new();
    let mut trace = Trace::new();
    let mut serial = crate::virtual_serial::VirtualSerial::empty();
    let mut can =
        crate::virtual_can::VirtualCan::new(&loaded.can, &crate::scenario::CanScenario::default())?;
    // A counterfactual seeds every logged channel as ground truth, so an unseeded
    // *channel* read still fails loud (like function/cone mode): a cone function
    // reading a channel the log does not carry is a genuine error, not a guess.
    env.default_unseeded_channels = false;

    let tick_budget = *budget;
    for i in 0..ticks {
        if i != 0 {
            *budget = tick_budget;
        }
        let t = i as f64 / base_rate_hz;

        // 1. Seed every logged channel from the log (zero-order hold) — the ground
        //    truth (precedence: log over calibration). Logged values are numeric;
        //    one landing on an enum-typed channel is coerced to the member with
        //    that declared value, exactly as scenario inputs and `.Set` are.
        for (path, series) in &log_inputs {
            let value = crate::expr::coerce_for_channel(path, series.sample(t), &loaded.project)?;
            env.set(path.clone(), value);
        }

        // 2. Layer the overrides on top (precedence: override over log). A constant
        //    is written directly; an expression is evaluated against the *logged*
        //    snapshot just seeded (so `CH = CH * k` reads the logged `CH`). Every
        //    expression is evaluated first, against the same logged snapshot, then
        //    the results are written together — so two overrides cannot observe one
        //    another's freshly-written value within the tick.
        let mut pending: Vec<(String, Value)> = Vec::with_capacity(prepared.len());
        // Override expressions run before the tick opens. Capture only their
        // source metadata in a temporary sink; channel and expression samples
        // would otherwise sit one element ahead of the time axis.
        let mut override_trace = Trace::new();
        override_trace.push_tick(t);
        for ov in &prepared {
            let value = match ov {
                PreparedOverride::Const { value, .. } => value.clone(),
                PreparedOverride::Expr {
                    wrapped,
                    script_name,
                    group,
                    fn_symbol,
                    ..
                } => {
                    // Re-parse the (pre-validated) wrapped snippet and evaluate its
                    // value node — the `Cst` and its borrowed node live together on
                    // this stack frame, so no self-referential storage is needed.
                    let cst = m1_core::parse(wrapped);
                    let value_node = override_value_node(&cst).ok_or_else(|| {
                        EvalError::UnsupportedConstruct {
                            kind: format!("override expression {wrapped:?} did not parse"),
                            at: 0,
                        }
                    })?;
                    let mut ctx = EvalCtx {
                        project: &loaded.project,
                        calib: &loaded.calib,
                        env: &mut env,
                        state: &mut state,
                        group: group.as_deref(),
                        fn_symbol: fn_symbol.as_deref(),
                        script_name,
                        dt: 1.0 / base_rate_hz,
                        scripts: &loaded.scripts,
                        signature_m1_types: Some(&loaded.signature_m1_types),
                        object_rules: Some(&loaded.object_rules),
                        depth: 0,
                        trace: Some(&mut override_trace),
                    };
                    let mut runtime = EvalRuntime {
                        time: EvalTime::periodic(
                            i as u64,
                            t,
                            1.0 / base_rate_hz,
                            1.0 / base_rate_hz,
                        ),
                        hardware: match hardware.as_mut() {
                            Some(hardware) => Some(&mut **hardware),
                            None => None,
                        },
                        serial: crate::expr::SerialRuntime::Shared(&mut serial),
                        can: crate::expr::CanRuntime::Shared(&mut can),
                        budget: crate::budget::Budget::Shared(&mut *budget),
                        source_origin: None,
                        evaluation_depth: 0,
                    };
                    crate::expr::eval_with_runtime(&value_node, &mut ctx, &mut runtime)?
                }
            };
            pending.push((ov.channel().to_string(), value));
        }
        trace.external.extend(override_trace.external);
        trace.hardware.extend(override_trace.hardware);
        trace.serial.extend(override_trace.serial);
        trace.can.extend(override_trace.can);
        for (path, value) in pending {
            let value = crate::expr::coerce_for_channel(&path, value, &loaded.project)?;
            env.set(path, value);
        }

        // 3. Open the tick.
        trace.push_tick(t);

        // 4. Run only the cone functions, writer-before-reader, each gated to its
        //    own declared rate with its own period as dt. Each recomputes its
        //    downstream channel from the overridden inputs; everything else holds
        //    its logged (or overridden) value.
        for (rated, plan) in rated.iter().zip(plans.iter()) {
            if i % plan.divisor != 0 {
                continue;
            }
            let sched = &rated.sched;
            let root = sched.script.cst.root();
            let mut ctx = EvalCtx {
                project: &loaded.project,
                calib: &loaded.calib,
                env: &mut env,
                state: &mut state,
                group: sched.group.as_deref(),
                fn_symbol: sched.fn_symbol.as_deref(),
                script_name: &sched.script.name,
                dt: plan.dt,
                scripts: &loaded.scripts,
                signature_m1_types: Some(&loaded.signature_m1_types),
                object_rules: Some(&loaded.object_rules),
                depth: 0,
                trace: Some(&mut trace),
            };
            let mut runtime = EvalRuntime {
                time: EvalTime::periodic(i as u64, t, 1.0 / base_rate_hz, plan.dt),
                hardware: match hardware.as_mut() {
                    Some(hardware) => Some(&mut **hardware),
                    None => None,
                },
                serial: crate::expr::SerialRuntime::Shared(&mut serial),
                can: crate::expr::CanRuntime::Shared(&mut can),
                budget: crate::budget::Budget::Shared(&mut *budget),
                source_origin: None,
                evaluation_depth: 0,
            };
            exec_script_with_runtime(&root, &mut ctx, &mut runtime)
                .map_err(|e| e.in_script(&sched.script.name, Some(t)))?;
        }

        // 5. Record every channel that did not record this tick by holding its env
        //    value: the cone's held writes, any channel with a column already, then
        //    the logged channels and the overrides — so the trace is a dense grid
        //    with the logged value on every pass-through channel and the recomputed
        //    value on every cone channel.
        for (path, series) in &log_inputs {
            let already = trace.has_channel_value_at_current_tick(path);
            if !already {
                let v = env.get(path).cloned().unwrap_or_else(|| series.sample(t));
                trace.record_external_channel(path.clone(), v);
            }
        }
        for ov in &prepared {
            let path = ov.channel();
            let already = trace.has_channel_value_at_current_tick(path);
            if !already && let Some(v) = env.get(path).cloned() {
                trace.record_external_channel(path.to_string(), v);
            }
        }
        hold_unwritten_channels(&scheduled_writes, &env, &mut trace);
        hold_trace_channels(&env, &mut trace);
    }

    Ok(trace)
}

/// A counterfactual override compiled for the tick loop: a canonical channel path
/// plus either a constant value or a pre-validated expression snippet re-parsed and
/// evaluated each tick against the logged snapshot.
enum PreparedOverride {
    /// A constant pinned every tick.
    Const { channel: String, value: Value },
    /// An expression evaluated each tick. `wrapped` is the snippet wrapped as an
    /// assignment (`__cf__ = <source>;`), validated to parse at preparation time
    /// and re-parsed per tick (the `Cst` + its borrowed node then live together on
    /// the tick stack frame — no self-referential storage). `group`/`fn_symbol` are
    /// the scope the expression resolves names in.
    Expr {
        channel: String,
        wrapped: String,
        /// Stable synthetic script identity for call sites inside this override.
        /// It contains both the input ordinal and canonical target so identical
        /// expression layouts in separate overrides cannot share state or trace
        /// provenance.
        script_name: String,
        group: Option<String>,
        fn_symbol: Option<String>,
    },
}

impl PreparedOverride {
    /// The canonical channel path this override writes.
    fn channel(&self) -> &str {
        match self {
            PreparedOverride::Const { channel, .. } | PreparedOverride::Expr { channel, .. } => {
                channel
            }
        }
    }
}

/// Compile each [`Override`] for the counterfactual tick loop: canonicalise its
/// channel against the project scope, and for an expression override wrap the
/// source as an assignment and validate that it parses (failing loud now rather
/// than mid-run).
///
/// The expression source is wrapped as an assignment (`__cf__ = <source>;`) — the
/// same re-parse trick [`crate::stmt`]'s expand statement uses — so the existing
/// assignment-value extraction reaches the bare expression node. The wrapped string
/// is kept and re-parsed each tick; an expression that does not parse to a single
/// assignment with a value fails loud here.
fn prepare_overrides(
    overrides: &[Override],
    loaded: &Loaded,
    group: Option<&str>,
    fn_symbol: Option<&str>,
) -> Result<Vec<PreparedOverride>, EvalError> {
    let no_locals = HashMap::new();
    overrides
        .iter()
        .enumerate()
        .map(|(ordinal, ov)| {
            let canon = match classify(ov.channel(), group, fn_symbol, &loaded.project, &no_locals)
            {
                Target::Symbol(p) => p,
                _ => ov.channel().to_string(),
            };
            match ov {
                Override::Const { value, .. } => Ok(PreparedOverride::Const {
                    channel: canon,
                    value: value.clone(),
                }),
                Override::Expr { source, .. } => {
                    let wrapped = format!("__cf__ = {source}\n;\n");
                    // Validate at preparation time: a snippet that does not parse to
                    // an assignment with a value node fails loud now, not mid-run.
                    let cst = m1_core::parse(&wrapped);
                    if let Some(diagnostic) = cst.syntax_diagnostics().first() {
                        let start = diagnostic
                            .byte_range
                            .start
                            .saturating_sub("__cf__ = ".len())
                            .min(source.len());
                        let end = diagnostic
                            .byte_range
                            .end
                            .saturating_sub("__cf__ = ".len())
                            .min(source.len());
                        return Err(EvalError::UnsupportedConstruct {
                            kind: format!(
                                "syntax error in override {canon} at bytes {start}..{end}: {}",
                                diagnostic.message
                            ),
                            at: start,
                        });
                    }
                    crate::syntax::validate(&cst.root(), &format!("override {canon}")).map_err(
                        |error| match error {
                            EvalError::UnsupportedConstruct { kind, at } => {
                                EvalError::UnsupportedConstruct {
                                    kind,
                                    at: at.saturating_sub("__cf__ = ".len()).min(source.len()),
                                }
                            }
                            other => other,
                        },
                    )?;
                    if override_value_node(&cst).is_none() {
                        return Err(EvalError::UnsupportedConstruct {
                            kind: format!(
                                "override {canon} must contain exactly one expression: {source:?}"
                            ),
                            at: 0,
                        });
                    }
                    Ok(PreparedOverride::Expr {
                        script_name: format!("<counterfactual-override:{ordinal}:{canon}>"),
                        channel: canon,
                        wrapped,
                        group: group.map(str::to_string),
                        fn_symbol: fn_symbol.map(str::to_string),
                    })
                }
            }
        })
        .collect()
}

/// The value (right-hand-side) node of the single wrapping assignment in a parsed
/// override snippet, if present. The override source was wrapped as
/// `__cf__ = <source>;`, so the assignment's `Value` field is the bare expression
/// to evaluate. Returns `None` when the snippet does not parse to an assignment with
/// a value (a fail-loud signal for the caller).
fn override_value_node(cst: &m1_core::Cst) -> Option<m1_core::Node<'_>> {
    use m1_core::{Field, Kind};
    let mut statements = cst
        .root()
        .child_nodes()
        .filter(|node| !matches!(node.kind(), Kind::LineComment | Kind::BlockComment));
    let statement = statements.next()?;
    if statement.kind() != Kind::AssignmentStatement || statements.next().is_some() {
        return None;
    }
    statement.child_by_field(Field::Value)
}

/// Topologically order `nodes` by the `edges` (`from` must precede `to`) using
/// Kahn's algorithm. Ties break by name for determinism. A cycle leaves some
/// nodes unscheduled; those are appended in sorted order so the run still covers
/// every needed function (ordering is best-effort, values are not).
fn topo_order(nodes: &BTreeSet<String>, edges: &[(String, String)]) -> Vec<String> {
    let mut indeg: BTreeMap<&str, usize> = nodes.iter().map(|n| (n.as_str(), 0)).collect();
    let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (from, to) in edges {
        if nodes.contains(from) && nodes.contains(to) && from != to {
            // Avoid double-counting a duplicate edge.
            if adj.entry(from.as_str()).or_default().insert(to.as_str()) {
                *indeg.get_mut(to.as_str()).unwrap() += 1;
            }
        }
    }

    // Ready set: indegree 0, ordered by name (BTreeSet gives sorted pop).
    let mut ready: BTreeSet<&str> = indeg
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(n, _)| *n)
        .collect();
    let mut out = Vec::with_capacity(nodes.len());
    while let Some(&n) = ready.iter().next() {
        ready.remove(n);
        out.push(n.to_string());
        if let Some(succs) = adj.get(n) {
            for &m in succs {
                let d = indeg.get_mut(m).unwrap();
                *d -= 1;
                if *d == 0 {
                    ready.insert(m);
                }
            }
        }
    }

    // Any node left out is part of a cycle; append in sorted order.
    if out.len() < nodes.len() {
        for n in nodes {
            if !out.iter().any(|o| o == n) {
                out.push(n.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::load;
    use crate::scenario::{InputKind, Scenario};
    use std::path::Path;

    #[test]
    fn scenario_input_coerces_into_enum_channel() {
        // Seeding an enum-typed channel with a plain scenario integer must
        // coerce it to the member with that declared value — the same rule the
        // imperative channel `.Set` applies — so script comparisons against
        // member literals work. Drive State declares Precharging = 2.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enums");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("enums fixture loads");
        let scenario = Scenario {
            mode: RunMode::Function("Demo.Report".to_string()),
            initial_state: vec![],
            duration_s: 0.02,
            base_rate_hz: 100.0,
            inputs: vec![InputSeries {
                channel: "Root.Demo.Mode".to_string(),
                kind: InputKind::Const(Value::m1_integer(2)),
            }],
            overrides: vec![],
            io: vec![],
            serial: Default::default(),
            can: Default::default(),
            allow_default_inputs: false,
        };
        let trace = run(&loaded, &scenario).expect("enum-seeded run evaluates");
        let flag = trace.channels.get("Root.Demo.Flag").expect("Flag traced");
        assert_eq!(
            flag.last()
                .and_then(|value| value.m1_scalar().ok())
                .map(|value| value.as_f64()),
            Some(1.0)
        );
    }

    #[test]
    fn incompatible_scenario_input_names_the_declared_channel_family() {
        // A scenario value cannot change a channel's declared M1 storage family.
        // The first incompatible sample fails at the seeding boundary before it
        // can enter the evaluator as a falsely typed f32 channel.
        let loaded = mini();
        let scenario = Scenario {
            mode: RunMode::Function("Demo.Update".to_string()),
            initial_state: vec![],
            duration_s: 1.0,
            base_rate_hz: 10.0,
            inputs: vec![InputSeries {
                channel: "Root.Demo.Speed".to_string(),
                kind: InputKind::Series(vec![
                    (0.0, Value::m1_float(1.0)),
                    (0.5, Value::Str("oops".to_string())),
                ]),
            }],
            overrides: vec![],
            io: vec![],
            serial: Default::default(),
            can: Default::default(),
            allow_default_inputs: false,
        };
        let err = run(&loaded, &scenario).expect_err("string input fails loud");
        let msg = err.to_string();
        assert!(
            msg.contains("Root.Demo.Speed") && msg.contains("FloatingPoint"),
            "error names the channel and required family: {msg}"
        );
        assert!(msg.contains("type error"), "inner error preserved: {msg}");
    }

    #[test]
    fn missing_input_error_names_script_at_first_tick() {
        // An unseeded strict-mode read fails loud on the first tick — and the
        // error still says which script was reading.
        let loaded = mini();
        let scenario = Scenario {
            mode: RunMode::Function("Demo.Update".to_string()),
            initial_state: vec![],
            duration_s: 0.02,
            base_rate_hz: 100.0,
            inputs: vec![],
            overrides: vec![],
            io: vec![],
            serial: Default::default(),
            can: Default::default(),
            allow_default_inputs: false,
        };
        let err = run(&loaded, &scenario).expect_err("unseeded input fails loud");
        let msg = err.to_string();
        assert!(
            msg.contains("Demo.Update.m1scr") && msg.contains("t = 0.000 s"),
            "error names script and first tick: {msg}"
        );
        assert!(
            msg.contains("missing scenario input"),
            "inner error preserved: {msg}"
        );
    }

    #[test]
    fn incompatible_nested_call_input_fails_at_scenario_boundary() {
        // The caller channel is f32, so an incompatible scenario string is
        // rejected before it can be forwarded through a nested call as a value
        // with the wrong storage family.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/userfn");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("userfn fixture loads");
        let scenario = Scenario::from_toml_str(
            r#"
mode = "function"
target = "Caller.Update"
duration_s = 0.01
base_rate_hz = 100.0

[[inputs]]
channel = "Root.Caller.Input"
const = "oops"
"#,
        )
        .expect("scenario parses");

        let err = run(&loaded, &scenario).expect_err("string input fails loud");
        let msg = err.to_string();
        assert!(
            msg.contains("Root.Caller.Input") && msg.contains("FloatingPoint"),
            "error names the channel and required family: {msg}"
        );
        assert!(msg.contains("type error"), "inner error preserved: {msg}");
    }

    fn mini() -> Loaded {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini");
        load(
            &dir.join("Project.m1prj"),
            Some(&dir.join("parameters.m1cfg")),
        )
        .expect("mini fixture loads")
    }

    fn multirate() -> Loaded {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/multirate");
        load(&dir.join("Project.m1prj"), None).expect("multirate fixture loads")
    }

    fn ratemix() -> Loaded {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ratemix");
        load(&dir.join("Project.m1prj"), None).expect("ratemix fixture loads")
    }

    fn trigger_fixture() -> Loaded {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/triggers");
        load(&dir.join("Project.m1prj"), None).expect("trigger fixture loads")
    }

    #[test]
    fn expansion_budget_includes_startup_and_resets_each_tick() {
        let mut loaded = multirate();
        for script in &mut loaded.scripts {
            script.cst = m1_core::parse("expand (i = 1 to 2) {}");
        }
        let mut scenario = Scenario::from_toml_str(
            "mode = \"whole-project\"\nduration_s = 0.01\nbase_rate_hz = 100.0",
        )
        .unwrap();
        let (plan, schedule) = build_whole_project_schedule(&loaded).unwrap();
        assert_eq!(schedule.len(), 4);
        assert_eq!(startup_schedule(&loaded, &scenario).len(), 1);
        for (limit, succeeds) in [(9, false), (10, true)] {
            let mut budget = crate::budget::ExpansionBudget {
                iterations_left: limit,
                ..Default::default()
            };
            let result = tick_loop(
                &loaded,
                &scenario,
                &schedule,
                100.0,
                Some(&plan),
                None,
                &mut budget,
            );
            assert_eq!(result.is_ok(), succeeds, "{result:?}");
            if let Err(error) = result {
                assert!(error.to_string().contains("iteration budget"));
            }
        }
        scenario.mode = RunMode::Function("MR.Fast Writer".into());
        scenario.duration_s = 0.02;
        let schedule = [ScheduledRated {
            sched: resolve_function(&loaded, "MR.Fast Writer").unwrap(),
            rate_hz: 100.0,
        }];
        for (limit, succeeds) in [(1, false), (2, true)] {
            let mut budget = crate::budget::ExpansionBudget {
                iterations_left: limit,
                ..Default::default()
            };
            let result = tick_loop(
                &loaded,
                &scenario,
                &schedule,
                100.0,
                None,
                None,
                &mut budget,
            );
            assert_eq!(result.is_ok(), succeeds, "{result:?}");
        }
    }

    #[test]
    fn expansion_budget_spans_counterfactual_overrides_and_inline_callees() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/userfn");
        let mut loaded = load(&dir.join("Project.m1prj"), None).unwrap();
        for script in &mut loaded.scripts {
            match script.name.as_str() {
                "Caller.Update.m1scr" => {
                    script.cst =
                        m1_core::parse("expand (i = 1 to 1) { Output = Helper.Compute(Input); }")
                }
                "Helper.Compute.m1scr" => {
                    script.cst = m1_core::parse("expand (j = 1 to 2) { Out = In.x * 2.0; }")
                }
                _ => {}
            }
        }
        let log = Log::from_csv("time,Root.Caller.Input\n0,3\n0.01,3\n", "budget test").unwrap();
        let overrides = [Override::parse("Root.Caller.Input=Helper.Compute(3.0)").unwrap()];
        let cfg = CounterfactualCfg {
            duration_s: 0.02,
            base_rate_hz: 100.0,
        };
        for (limit, succeeds) in [(4, false), (5, true)] {
            let mut budget = crate::budget::ExpansionBudget {
                iterations_left: limit,
                ..Default::default()
            };
            let result =
                run_counterfactual_inner(&loaded, &log, &overrides, &cfg, None, &mut budget);
            assert_eq!(result.is_ok(), succeeds, "{result:?}");
            if let Err(error) = result {
                assert!(error.to_string().contains("iteration budget"));
            }
        }
    }

    #[test]
    fn expanded_callee_uses_its_own_source_and_restores_caller_mapping() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/userfn");
        let mut loaded = load(&dir.join("Project.m1prj"), None).unwrap();
        let mut expected = BTreeSet::new();
        for script in &mut loaded.scripts {
            let source = match script.name.as_str() {
                "Caller.Update.m1scr" => {
                    "// é\nexpand (i = 9 to 10) { local X$(i) = i; Output = Helper.Compute(3.0); System.Ticks(); }"
                }
                "Helper.Compute.m1scr" => "expand (j = 1 to 1) { Out = Calculate.Max(In.x, 1.0); }",
                _ => continue,
            };
            script.cst = m1_core::parse(source);
            for node in script
                .cst
                .root()
                .descendants()
                .filter(|node| node.kind() == m1_core::Kind::CallExpression)
            {
                expected.insert((script.name.clone(), node.byte_range().start));
            }
        }
        let scenario = Scenario::from_toml_str("mode = \"function\"\ntarget = \"Caller.Update\"\nduration_s = 0.01\nbase_rate_hz = 100.0").unwrap();
        for _ in 0..2 {
            let trace = run(&loaded, &scenario).unwrap();
            assert_eq!(
                trace.exprs.keys().cloned().collect::<BTreeSet<_>>(),
                expected
            );
            assert_eq!(trace.channels["Root.Caller.Output"], [Value::m1_float(3.0)]);
        }
    }

    #[test]
    fn direct_loaded_sources_are_checked_before_analysis_or_execution() {
        let mut loaded = mini();
        let source = format!("Output = {}1.0{};", "(".repeat(2048), ")".repeat(2048));
        loaded.scripts[0].cst = m1_core::parse(&source);
        let report = crate::CoverageReport::analyse_loaded(&loaded);
        assert!(
            report
                .unsupported
                .iter()
                .any(|item| item.name.contains("source nesting"))
        );
        let sets =
            crate::summary::checked_io_sets(&loaded.scripts[0], &loaded.project, Some("Root.Demo"));
        assert!(
            sets.analysis_errors()
                .any(|error| error.contains("source nesting"))
        );
        let scenario = Scenario::from_toml_str("mode = \"function\"\ntarget = \"Demo.Update\"\nduration_s = 0.01\nbase_rate_hz = 100.0").unwrap();
        assert!(
            run(&loaded, &scenario)
                .unwrap_err()
                .to_string()
                .contains("source nesting")
        );
        assert!(
            run_counterfactual(
                &loaded,
                &consistent_log(),
                &[],
                &CounterfactualCfg {
                    duration_s: 0.01,
                    base_rate_hz: 100.0
                }
            )
            .unwrap_err()
            .to_string()
            .contains("source nesting")
        );
    }

    #[test]
    fn recursive_expanded_errors_restore_mapping_depth_and_locals() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/userfn");
        let mut loaded = load(&dir.join("Project.m1prj"), None).unwrap();
        let source = format!(
            "expand (i = 1 to 1) {{ {}{{ Out = Recur.Loop(In.n); }} }}",
            "if (false) {} else ".repeat(100)
        );
        let script = loaded
            .scripts
            .iter_mut()
            .find(|script| script.name == "Recur.Loop.m1scr")
            .unwrap();
        script.cst = m1_core::parse(&source);
        let mut env = Env::new();
        env.set_local("In.n", Value::m1_integer(1));
        env.set_local("i", Value::m1_integer(99));
        let mut state = StateStore::new();
        let mut ctx = EvalCtx {
            project: &loaded.project,
            calib: &loaded.calib,
            env: &mut env,
            state: &mut state,
            group: Some("Root.Recur"),
            fn_symbol: Some("Root.Recur.Loop"),
            script_name: "Recur.Loop.m1scr",
            dt: 0.01,
            scripts: &loaded.scripts,
            signature_m1_types: Some(&loaded.signature_m1_types),
            object_rules: Some(&loaded.object_rules),
            depth: 0,
            trace: None,
        };
        let mut runtime = EvalRuntime::from_public(0.01);
        let root = m1_core::parse(&source);
        let error = exec_script_with_runtime(&root.root(), &mut ctx, &mut runtime).unwrap_err();
        assert!(error.to_string().contains("evaluation nesting"), "{error}");
        assert!(error.to_string().contains("Recur.Loop.m1scr"));
        assert_eq!(runtime.evaluation_depth, 0);
        assert!(runtime.source_origin.is_none());
        assert_eq!(env.get_local("i"), Some(&Value::m1_integer(99)));
        assert_eq!(env.get_local("In.n"), Some(&Value::m1_integer(1)));
    }

    #[test]
    fn recovered_syntax_and_trailing_statements_reject_overrides() {
        let loaded = mini();
        for source in [
            "1.0; @@@",
            "1.0; Output = 2.0",
            "1.0;",
            "1.0; {}",
            "1.0; // swallowed suffix",
        ] {
            let overrides = [Override::Expr {
                channel: "Root.Demo.Speed".into(),
                source: source.into(),
            }];
            let error = match prepare_overrides(&overrides, &loaded, None, None) {
                Ok(_) => panic!("accepted override {source:?}"),
                Err(error) => error.to_string(),
            };
            assert!(
                error.contains("override") && error.contains("Root.Demo.Speed"),
                "{error}"
            );
        }
        for source in [
            "1.0",
            "(1.0 + 2.0) /* comment */",
            "1.0 / 0.0",
            "1.0 // trailing comment",
        ] {
            let overrides = [Override::Expr {
                channel: "Root.Demo.Speed".into(),
                source: source.into(),
            }];
            assert!(
                prepare_overrides(&overrides, &loaded, None, None).is_ok(),
                "{source}"
            );
        }
    }

    #[test]
    fn override_nesting_is_rejected_before_zero_tick_replay() {
        let loaded = mini();
        let log = Log::from_csv("time,Root.Demo.Speed\n0,1\n", "zero-duration").unwrap();
        assert_eq!(log.duration_s(), 0.0);
        let cfg = CounterfactualCfg {
            duration_s: 0.0,
            base_rate_hz: 100.0,
        };
        let valid = [Override::Expr {
            channel: "Root.Demo.Speed".into(),
            source: "1.0".into(),
        }];
        let trace = run_counterfactual(&loaded, &log, &valid, &cfg).unwrap();
        assert!(trace.time.is_empty(), "the control must execute zero ticks");

        let source = format!("true ? 1.0 : {}2.0{}", "(".repeat(32768), ")".repeat(32768));
        let overrides = [Override::Expr {
            channel: "Root.Demo.Speed".into(),
            source,
        }];
        let error = run_counterfactual(&loaded, &log, &overrides, &cfg).unwrap_err();
        assert!(error.to_string().contains("source nesting"), "{error}");
        assert!(
            error.to_string().contains("override Root.Demo.Speed"),
            "{error}"
        );
        match error.root_cause() {
            EvalError::UnsupportedConstruct { at, .. } => {
                assert_eq!(*at, 1033, "depth diagnostics use user-source byte offsets");
            }
            other => panic!("expected a source-depth error, got {other:?}"),
        }
    }

    #[test]
    fn schedule_arithmetic_rejects_overflow() {
        for rates in [[500.0, 200.0], [200.0, 500.0]] {
            assert_eq!(lcm_rate_hz(rates), Some(1000.0));
        }
        assert_eq!(lcm_rate_hz([1_000_000.0]), Some(1_000_000.0));
        assert_eq!(lcm_rate_hz([999_983.0, 999_979.0]), None);
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e18] {
            assert_eq!(lcm_rate_hz([500.0, rate]), None);
            assert_eq!(lcm_rate_hz([rate, 500.0]), None);
        }
        let upper = u64::MAX as f64;
        assert_eq!(millihertz(upper / 1000.0), None);
        assert!(millihertz(upper.next_down() / 1000.0).is_some());
        let huge = upper.next_down() / 1000.0;
        assert_eq!(lcm_rate_hz([500.0, huge]), None);
        assert_eq!(lcm_rate_hz([huge, 500.0]), None);
        let divisor = exact_divisor(4_294_967.296, 0.001, None);
        if usize::BITS >= 64 {
            assert_eq!(divisor.unwrap() as u64, 1_u64 << 32);
        } else {
            assert!(divisor.is_err());
        }
        assert_eq!(millihertz(0.0001), None);
    }

    #[test]
    fn auto_base_is_lcm_of_scheduled_rates() {
        // 500 Hz and 200 Hz do not divide each other: neither rate can serve as
        // the base without a fractional divisor. The auto base must be their
        // least common multiple (1000 Hz) so both have exact integer periods.
        // A 0.01 s run therefore spans 10 ticks (not 5 at a 500 Hz base).
        let loaded = ratemix();
        let toml = r#"
mode = "whole-project"
duration_s = 0.01
allow_default_inputs = true

[[inputs]]
channel = "Root.RX.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("auto-base ratemix run succeeds");
        assert_eq!(trace.time.len(), 10, "auto base = lcm(500, 200) = 1000 Hz");
    }

    #[test]
    fn exact_invocation_counts_and_dt_at_500_and_200_hz() {
        // Over exactly one second the 500 Hz counter must run exactly 500 times
        // and the 200 Hz counter exactly 200 times — the rounded-divisor
        // scheduler ran the 200 Hz function 167 times (round(500/200) = 3) on a
        // 500 Hz base. Each function counts its own invocations.
        //
        // `Integral.Normal` accumulates in M1 binary32. Reproduce those 199
        // additions here so the assertion checks both the exact 5 ms schedule
        // and binary32 rounding at every state update.
        let loaded = ratemix();
        let toml = r#"
mode = "whole-project"
duration_s = 1.0
allow_default_inputs = true

[[inputs]]
channel = "Root.RX.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("ratemix run succeeds");

        let last_f64 = |name: &str| -> f64 {
            match trace.channels.get(name).expect(name).last().expect(name) {
                Value::M1(M1Scalar::FloatingPoint(x)) => f64::from(*x),
                other => panic!("expected float for {name}, got {other:?}"),
            }
        };
        assert_eq!(last_f64("Root.RX.Fast Count"), 500.0, "500 Hz runs/second");
        assert_eq!(last_f64("Root.RX.Mid Count"), 200.0, "200 Hz runs/second");
        let total = last_f64("Root.RX.Mid Total");
        let dt = 0.005_f32;
        let expected = (1..200).fold(0.0_f32, |acc, _| acc + (3.0 + 3.0) * 0.5 * dt);
        assert_eq!(total, f64::from(expected));
    }

    #[test]
    fn whole_project_is_strict_by_default_on_unseeded_channels() {
        // ratemix's counters read their own (unseeded) channels. Whole-project
        // mode used to silently substitute type-correct defaults for every
        // unseeded read; strict fail-loud is now the default and defaulting is
        // the scenario's explicit opt-in (`allow_default_inputs = true`).
        let loaded = ratemix();
        let toml = r#"
mode = "whole-project"
duration_s = 0.01

[[inputs]]
channel = "Root.RX.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let err = run(&loaded, &scenario).expect_err("unseeded channel must fail loud");
        assert!(
            matches!(err.root_cause(), EvalError::MissingInput { .. }),
            "expected MissingInput, got {err:?}"
        );
    }

    #[test]
    fn allow_default_inputs_defaults_and_reports_substitutions() {
        // With the explicit opt-in, unseeded channel reads fall back to their
        // type-correct startup defaults — and every substitution is REPORTED on
        // the trace: channel, substituted value, and the first reading script.
        let loaded = ratemix();
        let toml = r#"
mode = "whole-project"
duration_s = 0.01
allow_default_inputs = true

[[inputs]]
channel = "Root.RX.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("opt-in defaulted run succeeds");
        let fast = trace
            .defaulted
            .get("Root.RX.Fast Count")
            .expect("Fast Count substitution reported");
        assert_eq!(fast.value, Value::m1_float(0.0));
        assert_eq!(fast.first_reader, "RX.Fast Counter.m1scr");
        assert!(
            trace.defaulted.contains_key("Root.RX.Mid Count"),
            "Mid Count substitution reported: {:?}",
            trace.defaulted.keys().collect::<Vec<_>>()
        );
        // The seeded input is NOT a substitution.
        assert!(!trace.defaulted.contains_key("Root.RX.Seed"));
    }

    #[test]
    fn invalid_table_is_strict_unless_whole_project_defaults_are_enabled() {
        let temp = tempfile::tempdir().expect("temp project");
        let scripts = temp.path().join("Scripts");
        std::fs::create_dir(&scripts).expect("create scripts directory");
        std::fs::write(
            temp.path().join("Project.m1prj"),
            r#"<?xml version="1.0"?>
<MoTeCM1BuildSession>
 <Project Name="Invalid table" TargetHardware="ecu120">
  <ComponentStream><List>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.T"/>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.Events"/>
   <Component Classname="BuiltIn.EventKernel" Name="Root.Events.On 100Hz"/>
   <Component Classname="BuiltIn.Channel" Name="Root.T.Input"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.Channel" Name="Root.T.Output"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.Table" Name="Root.T.Map"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.FuncUser" Filename="T.Update.m1scr" Name="Root.T.Update">
    <Props SelectedTrigger="Root.Events.On 100Hz"/>
   </Component>
  </List></ComponentStream>
 </Project>
</MoTeCM1BuildSession>
"#,
        )
        .expect("write project");
        std::fs::write(
            scripts.join("T.Update.m1scr"),
            "Output = Map.Lookup(Input);\n",
        )
        .expect("write script");
        std::fs::write(
            temp.path().join("parameters.m1cfg"),
            r#"<?xml version="1.0"?>
<Configuration><Group Name="">
 <Table Name="T.Map">
  <X><Cells Type="f32"><Cell Site="0,0,0">0</Cell><Cell Site="1,0,0">0</Cell></Cells></X>
  <Body><Cells Type="f32"><Cell Site="0,0,0">10</Cell><Cell Site="1,0,0">20</Cell></Cells></Body>
 </Table>
</Group></Configuration>
"#,
        )
        .expect("write calibration");
        let loaded = load(
            &temp.path().join("Project.m1prj"),
            Some(&temp.path().join("parameters.m1cfg")),
        )
        .expect("project loads");
        let mut scenario = Scenario::from_toml_str(
            r#"
mode = "whole-project"
duration_s = 0.01
base_rate_hz = 100.0
allow_default_inputs = true

[[inputs]]
channel = "Root.T.Input"
const = 5.0
"#,
        )
        .expect("scenario parses");

        scenario.allow_default_inputs = false;
        let error = run(&loaded, &scenario).expect_err("strict run rejects invalid calibration");
        assert!(matches!(
            error.root_cause(),
            EvalError::MissingCalibration { .. }
        ));

        scenario.allow_default_inputs = true;
        let trace = run(&loaded, &scenario).expect("permissive run defaults invalid table");
        let substitution = trace
            .defaulted
            .get("Root.T.Map")
            .expect("table substitution is reported");
        assert_eq!(substitution.value, Value::m1_float(0.0));
        assert_eq!(substitution.first_reader, "T.Update.m1scr");
        assert!(trace.external.contains("Root.T.Map"));
        assert_eq!(
            trace.channel_value_at_tick("Root.T.Output", 0),
            Some(&Value::m1_float(0.0))
        );
    }

    #[test]
    fn startup_functions_run_once_before_the_periodic_loop() {
        // The multirate fixture's Root.MR.Init (On Startup) writes Started = 1.
        // Whole-project mode used to skip startup functions entirely; they now
        // run exactly once, before the first periodic tick, and their outputs
        // hold (zero-order) across the whole trace.
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.05
base_rate_hz = 100.0

[[initial_state]]
channel = "Root.MR.Started"
value = { floating_point = 99.0 }

[[inputs]]
channel = "Root.MR.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("whole-project run succeeds");
        let started = trace
            .channels
            .get("Root.MR.Started")
            .expect("startup-written channel appears in the trace");
        assert_eq!(started.len(), 5, "held across every tick");
        assert!(
            started.iter().all(|v| *v == Value::m1_float(1.0)),
            "startup overwrote the seed once and its output holds: {started:?}"
        );
        assert!(
            (0..trace.time.len())
                .all(|tick| !trace.channel_is_external_at_tick("Root.MR.Started", tick)),
            "startup-written values retain computed provenance"
        );
    }

    #[test]
    fn startup_external_hardware_sources_are_retained_on_the_real_trace() {
        let temp = tempfile::tempdir().expect("temp project");
        let scripts = temp.path().join("Scripts");
        std::fs::create_dir(&scripts).expect("create scripts directory");
        std::fs::write(
            temp.path().join("Project.m1prj"),
            r#"<?xml version="1.0"?>
<MoTeCM1BuildSession>
 <Project Name="Startup External" TargetHardware="ecu120">
  <ComponentStream><List>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.T"/>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.Events"/>
   <Component Classname="BuiltIn.EventKernel" Name="Root.Events.On Startup"/>
   <Component Classname="BuiltIn.Channel" Name="Root.T.Started"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.FuncUser" Filename="T.Init.m1scr" Name="Root.T.Init">
    <Props SelectedTrigger="Root.Events.On Startup"/>
   </Component>
  </List></ComponentStream>
 </Project>
</MoTeCM1BuildSession>
"#,
        )
        .expect("write project");
        std::fs::write(
            scripts.join("T.Init.m1scr"),
            "Started = CanComms.GetFloat(1u, 2);\n",
        )
        .expect("write startup script");
        let loaded = load(&temp.path().join("Project.m1prj"), None).expect("project loads");
        let scenario = Scenario::from_toml_str(
            r#"
mode = "whole-project"
duration_s = 0.01
base_rate_hz = 100.0

[[io]]
call = "CanComms.GetFloat"
const = 0.0
"#,
        )
        .expect("scenario parses");

        let trace = run(&loaded, &scenario).expect("startup run succeeds");
        assert!(trace.external.contains("CanComms.GetFloat"));
        assert!(trace.hardware.iter().any(|item| {
            item.source_call == "CanComms.GetFloat"
                && item.source == crate::hardware::HardwareValueSource::ScenarioWildcard
        }));
        assert_eq!(
            trace.channel_value_at_tick("Root.T.Started", 0),
            Some(&Value::m1_float(0.0))
        );
    }

    #[test]
    fn pinned_base_not_exactly_divisible_is_rejected() {
        // A pinned 500 Hz base cannot represent a 200 Hz function exactly
        // (500/200 = 2.5): the run must fail loud rather than round the divisor
        // and silently run the function at ~166.7 Hz.
        let loaded = ratemix();
        let toml = r#"
mode = "whole-project"
duration_s = 0.01
base_rate_hz = 500.0

[[inputs]]
channel = "Root.RX.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let err = run(&loaded, &scenario).expect_err("500 Hz base with a 200 Hz rate must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("200") && msg.contains("500"),
            "error names the incompatible rate and base: {msg}"
        );
    }

    #[test]
    fn pinned_base_below_fastest_rate_is_rejected() {
        // A 50 Hz base cannot schedule the multirate fixture's 100 Hz functions:
        // the old scheduler clamped the divisor to 1 and silently ran them at
        // 50 Hz. It must fail loud instead.
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.1
base_rate_hz = 50.0

[[inputs]]
channel = "Root.MR.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let err = run(&loaded, &scenario).expect_err("base below fastest rate must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("100") && msg.contains("50"),
            "error names the too-fast rate and the base: {msg}"
        );
    }

    #[test]
    fn enumerate_scheduled_keeps_periodic_excludes_startup() {
        // The multirate fixture has four periodic functions (two 50 Hz, two
        // 100 Hz) plus an On-Startup function whose call_rate_hz is None. The
        // schedule must include exactly the four rated functions and exclude
        // the startup one.
        let loaded = multirate();
        let rated = enumerate_scheduled(&loaded);

        let by_fn: std::collections::HashMap<String, f64> = rated
            .iter()
            .map(|r| (r.sched.fn_symbol.clone().unwrap(), r.rate_hz))
            .collect();

        assert_eq!(by_fn.len(), 4, "exactly four periodic functions: {by_fn:?}");
        assert_eq!(by_fn.get("Root.MR.Slow Writer"), Some(&50.0));
        assert_eq!(by_fn.get("Root.MR.Slow Integrator"), Some(&50.0));
        assert_eq!(by_fn.get("Root.MR.Fast Writer"), Some(&100.0));
        assert_eq!(by_fn.get("Root.MR.Fast Reader"), Some(&100.0));
        // The On-Startup function (call_rate_hz = None) is excluded entirely.
        assert!(
            !by_fn.contains_key("Root.MR.Init"),
            "startup function must not be scheduled: {by_fn:?}"
        );
    }

    #[test]
    fn enumerate_scheduled_is_rate_sorted_fastest_first() {
        // The deterministic baseline ordering is fastest-rate-first (the
        // dependency layer refines within a rate). So both 100 Hz functions
        // precede the two 50 Hz ones.
        let loaded = multirate();
        let rated = enumerate_scheduled(&loaded);
        let rates: Vec<f64> = rated.iter().map(|r| r.rate_hz).collect();
        assert_eq!(
            rates,
            vec![100.0, 100.0, 50.0, 50.0],
            "fastest-first baseline"
        );
    }

    #[test]
    fn parameterized_trigger_runs_at_its_effective_rate() {
        let loaded = trigger_fixture();
        let rated = enumerate_scheduled(&loaded);
        let by_fn: std::collections::HashMap<String, f64> = rated
            .iter()
            .map(|entry| {
                (
                    entry
                        .sched
                        .fn_symbol
                        .clone()
                        .expect("scheduled function has a symbol"),
                    entry.rate_hz,
                )
            })
            .collect();
        assert_eq!(by_fn.get("Root.T.Direct"), Some(&100.0));
        assert_eq!(by_fn.get("Root.T.Grouped"), Some(&50.0));
        assert_eq!(by_fn.get("Root.T.Parameterized"), Some(&200.0));
        for excluded in [
            "Root.T.Startup",
            "Root.T.Helper",
            "Root.T.Unscheduled",
            "Root.T.Invalid",
        ] {
            assert!(
                !by_fn.contains_key(excluded),
                "{excluded} must not be periodic"
            );
        }

        let scenario = Scenario::from_toml_str(
            r#"
mode = "whole-project"
duration_s = 0.01
"#,
        )
        .expect("scenario parses");
        let trace = run(&loaded, &scenario).expect("resolved schedule executes");
        assert_eq!(trace.time.len(), 2, "auto base is 200 Hz");
        assert_eq!(
            trace.channels.get("Root.T.Parameterized Out"),
            Some(&vec![Value::m1_float(3.0), Value::m1_float(3.0)])
        );
        assert_eq!(
            trace.channels.get("Root.T.Started"),
            Some(&vec![Value::m1_float(4.0), Value::m1_float(4.0)])
        );
        assert!(!trace.channels.contains_key("Root.T.Unscheduled Out"));
        assert!(!trace.channels.contains_key("Root.T.Invalid Out"));
    }

    #[test]
    fn dependency_plan_orders_writers_before_readers_across_rates() {
        // Slow Writer feeds Fast Writer, which feeds Fast Reader. The global
        // dependency chain therefore overrides rate-first order. Slow Integrator
        // is independent and wins the isolated ready-node name tie at 50 Hz.
        let loaded = multirate();
        let (_, ordered) = build_whole_project_schedule(&loaded).expect("schedule plan builds");
        let order: Vec<String> = ordered
            .iter()
            .map(|r| r.sched.fn_symbol.clone().unwrap())
            .collect();
        assert_eq!(
            order,
            vec![
                "Root.MR.Slow Integrator".to_string(),
                "Root.MR.Slow Writer".to_string(),
                "Root.MR.Fast Writer".to_string(),
                "Root.MR.Fast Reader".to_string(),
            ],
            "global dependencies override the isolated ready-node tie: {order:?}"
        );
    }

    #[test]
    fn whole_project_run_computes_every_scheduled_channel() {
        // End-to-end whole-project run over the multirate fixture. With Seed = 3
        // (constant input), Slow Writer computes Slow Out = 6. The 100 Hz Fast
        // Writer reads Slow Out across rates. The global dependency plan runs
        // Slow Writer first on common due ticks; odd fast ticks read the held
        // value. Therefore Fast Shared = 7 and Fast Out = 70 on every tick. Within the
        // 100 Hz group the order runs Fast Writer before Fast Reader, so Fast Out
        // sees the freshly-written Fast Shared the same tick. (Per-divisor
        // rate-gating is P2-B; here every function runs every tick.)
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.05
base_rate_hz = 100.0

[[inputs]]
channel = "Root.MR.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("whole-project run succeeds");

        assert_eq!(trace.time.len(), 5);
        let slow = trace.channels.get("Root.MR.Slow Out").expect("Slow Out");
        let shared = trace
            .channels
            .get("Root.MR.Fast Shared")
            .expect("Fast Shared");
        let fast = trace.channels.get("Root.MR.Fast Out").expect("Fast Out");
        assert!(slow.iter().all(|v| *v == Value::m1_float(6.0)), "{slow:?}");
        assert!(
            shared.iter().all(|v| *v == Value::m1_float(7.0)),
            "{shared:?}"
        );
        assert!(fast.iter().all(|v| *v == Value::m1_float(70.0)), "{fast:?}");

        // The startup function runs exactly once before the periodic loop, so
        // its marker channel is present and holds its startup value.
        let started = trace.channels.get("Root.MR.Started").expect("Started");
        assert!(
            started.iter().all(|v| *v == Value::m1_float(1.0)),
            "startup marker holds: {started:?}"
        );
    }

    #[test]
    fn whole_project_run_is_deterministic() {
        // Same scenario twice over the multirate fixture must produce identical
        // traces — the strongest determinism check for the scheduler.
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.05
base_rate_hz = 100.0

[[inputs]]
channel = "Root.MR.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let a = run(&loaded, &scenario).expect("run a");
        let b = run(&loaded, &scenario).expect("run b");
        assert_eq!(a.time, b.time);
        assert_eq!(a.channels, b.channels);
    }

    #[test]
    fn schedule_trace_marks_cross_rate_dependency_current_then_held() {
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.03
base_rate_hz = 100.0
allow_default_inputs = true

[[inputs]]
channel = "Root.MR.Seed"
const = 2.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("whole-project run succeeds");

        let fast_writer_inputs: Vec<_> = trace
            .schedule_executions
            .iter()
            .filter(|execution| execution.function == "Root.MR.Fast Writer")
            .map(|execution| {
                let slow_out = execution
                    .inputs
                    .iter()
                    .find(|input| input.channel == "Root.MR.Slow Out")
                    .expect("Fast Writer depends on Slow Out");
                (
                    execution.time.base_tick,
                    slow_out.writer_due,
                    slow_out.source,
                    slow_out.external,
                )
            })
            .collect();

        assert_eq!(
            fast_writer_inputs,
            vec![
                (0, true, ScheduleInputSource::CurrentTick, false),
                (1, false, ScheduleInputSource::Held, false),
                (2, true, ScheduleInputSource::CurrentTick, false),
            ],
            "dependency freshness follows actual writer executions"
        );
    }

    #[test]
    fn schedule_trace_marks_due_conditional_writer_skip_as_held() {
        let temp = tempfile::tempdir().expect("temp project");
        let scripts = temp.path().join("Scripts");
        std::fs::create_dir(&scripts).expect("create scripts directory");
        std::fs::write(
            temp.path().join("Project.m1prj"),
            r#"<?xml version="1.0"?>
<MoTeCM1BuildSession>
 <Project Name="Conditional Schedule" TargetHardware="ecu120">
  <ComponentStream><List>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.T"/>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.Events"/>
   <Component Classname="BuiltIn.EventKernel" Name="Root.Events.On 100Hz"/>
   <Component Classname="BuiltIn.Channel" Name="Root.T.A"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.Channel" Name="Root.T.B"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.Channel" Name="Root.T.Enable"><Props Type="bool"/></Component>
   <Component Classname="BuiltIn.Channel" Name="Root.T.Seed"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.FuncUser" Filename="T.Writer.m1scr" Name="Root.T.Writer">
    <Props SelectedTrigger="Root.Events.On 100Hz"/>
   </Component>
   <Component Classname="BuiltIn.FuncUser" Filename="T.Reader.m1scr" Name="Root.T.Reader">
    <Props SelectedTrigger="Root.Events.On 100Hz"/>
   </Component>
  </List></ComponentStream>
 </Project>
</MoTeCM1BuildSession>
"#,
        )
        .expect("write project");
        std::fs::write(
            scripts.join("T.Writer.m1scr"),
            "if (Enable)\n{\n\tA = Seed;\n}\n",
        )
        .expect("write writer");
        std::fs::write(scripts.join("T.Reader.m1scr"), "B = A;\n").expect("write reader");
        let loaded = load(&temp.path().join("Project.m1prj"), None).expect("project loads");
        let scenario = Scenario::from_toml_str(
            r#"
mode = "whole-project"
duration_s = 0.01
base_rate_hz = 100.0

[[initial_state]]
channel = "Root.T.A"
value = { floating_point = 7.0 }

[[inputs]]
channel = "Root.T.Enable"
const = false
"#,
        )
        .expect("scenario parses");

        let trace = run(&loaded, &scenario).expect("whole-project run succeeds");
        let reader = trace
            .schedule_executions
            .iter()
            .find(|execution| execution.function == "Root.T.Reader")
            .expect("reader executed");
        let input = reader
            .inputs
            .iter()
            .find(|input| input.channel == "Root.T.A")
            .expect("Reader depends on A");

        assert!(input.writer_due, "Writer was due on tick zero");
        assert_eq!(input.source, ScheduleInputSource::Held);
        assert!(
            input.external,
            "initial state is external until a writer assigns"
        );
        assert_eq!(
            trace.channel_value_at_tick("Root.T.B", 0),
            Some(&Value::m1_float(7.0))
        );
    }

    #[test]
    fn failed_scheduled_execution_does_not_continue_to_later_due_functions() {
        #[derive(Default)]
        struct CallProbe {
            calls: Vec<String>,
        }

        impl HardwareAdapter for CallProbe {
            fn call(
                &mut self,
                call: &crate::hardware::HardwareCall,
            ) -> Result<crate::hardware::AdapterReply, EvalError> {
                self.calls.push(call.canonical_name());
                Ok(crate::hardware::AdapterReply::Unhandled)
            }
        }

        let temp = tempfile::tempdir().expect("temp project");
        let scripts = temp.path().join("Scripts");
        std::fs::create_dir(&scripts).expect("create scripts directory");
        std::fs::write(
            temp.path().join("Project.m1prj"),
            r#"<?xml version="1.0"?>
<MoTeCM1BuildSession>
 <Project Name="Execution failure" TargetHardware="ecu120">
  <ComponentStream><List>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.T"/>
   <Component Classname="BuiltIn.GroupCompound" Name="Root.Events"/>
   <Component Classname="BuiltIn.EventKernel" Name="Root.Events.On 100Hz"/>
   <Component Classname="BuiltIn.Channel" Name="Root.T.A"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.Channel" Name="Root.T.B"><Props Type="f32"/></Component>
   <Component Classname="BuiltIn.FuncUser" Filename="T.A Failing.m1scr" Name="Root.T.A Failing"><Props SelectedTrigger="Root.Events.On 100Hz"/></Component>
   <Component Classname="BuiltIn.FuncUser" Filename="T.B Later.m1scr" Name="Root.T.B Later"><Props SelectedTrigger="Root.Events.On 100Hz"/></Component>
  </List></ComponentStream>
 </Project>
</MoTeCM1BuildSession>
"#,
        )
        .expect("write project");
        std::fs::write(scripts.join("T.A Failing.m1scr"), "A = Missing;\n")
            .expect("write failing script");
        std::fs::write(scripts.join("T.B Later.m1scr"), "B = System.Ticks();\n")
            .expect("write later script");

        let loaded = load(&temp.path().join("Project.m1prj"), None).expect("project loads");
        let scenario = Scenario::from_toml_str(
            "mode = \"whole-project\"\nduration_s = 0.01\nbase_rate_hz = 100.0\n",
        )
        .expect("scenario parses");
        let mut probe = CallProbe::default();
        let error = run_with_adapter(&loaded, &scenario, &mut probe)
            .expect_err("failing function aborts the due set");

        assert!(error.to_string().contains("Missing"), "{error}");
        assert!(
            probe.calls.is_empty(),
            "the later function must not execute after an earlier failure: {:?}",
            probe.calls
        );
    }

    #[test]
    fn rate_gated_slow_function_updates_on_its_ticks_and_holds_between() {
        // base_rate = 100 Hz. The 50 Hz Slow Writer has divisor 2, so it runs on
        // even base ticks (0, 2, 4, …) and holds its outputs between. We observe
        // `Slow Echo` (= Seed*2) — a channel nothing reads, so there is no
        // cross-rate first-tick dependency to seed and the column shows the pure
        // zero-order-hold. Drive Seed with a per-tick-distinct series so a fresh
        // run produces a fresh value; the held ticks must repeat the previous
        // run's value.
        //
        // Seed series (t in s): 0.00->1, 0.01->2, 0.02->3, 0.03->4, 0.04->5, …
        // Slow Echo = Seed*2 computed only on even ticks:
        //   tick 0 (t=0.00, Seed=1): Slow Echo = 2     (run)
        //   tick 1 (t=0.01):         Slow Echo = 2     (held — NOT 4)
        //   tick 2 (t=0.02, Seed=3): Slow Echo = 6     (run)
        //   tick 3 (t=0.03):         Slow Echo = 6     (held — NOT 8)
        //   tick 4 (t=0.04, Seed=5): Slow Echo = 10    (run)
        //   tick 5 (t=0.05):         Slow Echo = 10    (held)
        //
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.06
base_rate_hz = 100.0

[[inputs]]
channel = "Root.MR.Seed"
series = [[0.0, 1.0], [0.01, 2.0], [0.02, 3.0], [0.03, 4.0], [0.04, 5.0], [0.05, 6.0]]
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("rate-gated run succeeds");

        assert_eq!(trace.time.len(), 6);
        let slow = trace.channels.get("Root.MR.Slow Echo").expect("Slow Echo");
        let got: Vec<f64> = slow
            .iter()
            .map(|v| match v {
                Value::M1(M1Scalar::FloatingPoint(x)) => f64::from(*x),
                other => panic!("expected float, got {other:?}"),
            })
            .collect();
        assert_eq!(
            got,
            vec![2.0, 2.0, 6.0, 6.0, 10.0, 10.0],
            "50 Hz Slow Echo updates on even ticks and holds between"
        );
    }

    #[test]
    fn rate_gated_integral_accumulates_with_its_own_dt_not_base_dt() {
        // The 50 Hz Slow Integrator integrates Seed (constant 2.0) into Slow Total.
        // It runs once every 2 base ticks (divisor 2 at a 100 Hz base) and must
        // accumulate with dt = 1/50 = 0.02 s — its OWN period — not the 0.01 base
        // dt. Trapezoidal Integral.Normal with a constant rate r = 2.0 and dt:
        //   run 0: 0
        //   run 1: 0 + (2+2)/2 * dt = 2*dt
        //   run k: 2*dt*k
        // With the correct dt = 0.02 the accumulator advances by 0.04 each run; a
        // bug that fed the base dt = 0.01 would advance by 0.02 (half) — the test
        // distinguishes the two.
        //
        // Base ticks (100 Hz) over 0.12 s = 12 ticks. The integrator runs on the
        // even ticks (0,2,4,6,8,10) = 6 runs, holding Slow Total between:
        //   tick 0  run0: 0.00
        //   tick 1  held: 0.00
        //   tick 2  run1: 0.04
        //   tick 3  held: 0.04
        //   tick 4  run2: 0.08
        //   tick 5  held: 0.08
        //   tick 6  run3: 0.12
        //   …
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.12
base_rate_hz = 100.0

[[inputs]]
channel = "Root.MR.Seed"
const = 2.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("rate-gated integral run succeeds");

        assert_eq!(trace.time.len(), 12);
        let total = trace
            .channels
            .get("Root.MR.Slow Total")
            .expect("Slow Total");
        let got: Vec<f64> = total
            .iter()
            .map(|v| match v {
                Value::M1(M1Scalar::FloatingPoint(x)) => f64::from(*x),
                other => panic!("expected float, got {other:?}"),
            })
            .collect();
        let expected = [
            0.00, 0.00, 0.04, 0.04, 0.08, 0.08, 0.12, 0.12, 0.16, 0.16, 0.20, 0.20,
        ];
        for (g, e) in got.iter().zip(expected.iter()) {
            assert!(
                (g - e).abs() < 1e-6,
                "rate-correct dt=0.02 accumulation: got {got:?}, expected {expected:?}"
            );
        }
    }

    #[test]
    fn base_rate_defaults_to_lcm_of_scheduled_rates_when_unset() {
        // With base_rate_hz omitted (0.0 = "auto"), the whole-project runner uses
        // the least common multiple of the scheduled rates as the base tick —
        // lcm(100, 50) = 100 Hz here, so a 0.05 s run produces 5 ticks, the
        // 100 Hz functions run every tick, and the 50 Hz ones run every other.
        let loaded = multirate();
        let toml = r#"
mode = "whole-project"
duration_s = 0.05

[[inputs]]
channel = "Root.MR.Seed"
const = 3.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("auto-base-rate run succeeds");

        // 0.05 s at the auto base of 100 Hz = 5 ticks.
        assert_eq!(
            trace.time.len(),
            5,
            "auto base = lcm of scheduled rates (100 Hz)"
        );
        // The fast function runs every tick. It reads freshly written Slow Out
        // on common due ticks and the held value between them.
        let fast = trace.channels.get("Root.MR.Fast Out").expect("Fast Out");
        assert_eq!(fast.len(), 5, "fast channel present every tick");
    }

    #[test]
    fn scenario_rejects_non_finite_timing() {
        for value in ["nan", "inf", "-inf"] {
            for field in ["duration_s", "base_rate_hz"] {
                let source = format!("mode = \"whole-project\"\n{field} = {value}\n");
                assert!(Scenario::from_toml_str(&source).is_err(), "{source}");
            }
        }
    }

    #[test]
    fn partial_tick_intervals_include_every_instant_before_end() {
        let loaded = mini();
        let log = consistent_log();
        let cf = counterfactual();
        for (duration, rate, count) in [
            (0.01, 10.0, 1),
            (0.14, 10.0, 2),
            (0.3, 10.0, 3),
            (0.07, 100.0, 7),
            (0.1_f64.next_up(), 10.0, 2),
            (0.1_f64.next_down(), 10.0, 1),
        ] {
            let source = format!(
                r#"mode = "function"
                target = "Demo.Update"
                duration_s = {duration:?}
                base_rate_hz = {rate:?}
                [[inputs]]
                channel = "Root.Demo.Speed"
                const = 20.0"#
            );
            let scenario = Scenario::from_toml_str(&source).unwrap();
            let expected: Vec<_> = (0..count).map(|i| i as f64 / rate).collect();
            let trace = run(&loaded, &scenario).unwrap();
            assert_eq!(trace.time, expected, "{duration} at {rate} Hz");
            assert_eq!(trace.channels["Root.Demo.Output"].len(), count);
            let cfg = CounterfactualCfg {
                duration_s: duration,
                base_rate_hz: rate,
            };
            let trace = run_counterfactual(&cf, &log, &[], &cfg).unwrap();
            assert_eq!(trace.time, expected);
        }
    }

    #[test]
    fn tick_grid_bounds_and_float_boundaries() {
        assert_eq!(tick_count(MAX_TICKS as f64, 1.0).unwrap(), MAX_TICKS);
        assert!(tick_count(MAX_TICKS as f64 + 1.0, 1.0).is_err());
        assert!(tick_count(f64::MAX, f64::MAX).is_err());
        assert_eq!(tick_count(f64::from_bits(1), 1.0).unwrap(), 1);
        for rate in [1.0, 3.0, 10.0, 100.0] {
            for n in 1..100 {
                let end = n as f64 / rate;
                for duration in [end.next_down(), end, end.next_up()] {
                    let expected = (0..=n + 1)
                        .filter(|&i| (i as f64) / rate < duration)
                        .count();
                    assert_eq!(tick_count(duration, rate).unwrap(), expected);
                }
            }
        }
    }

    #[test]
    fn public_runners_reject_invalid_timing() {
        struct NoCalls;
        impl HardwareAdapter for NoCalls {
            fn call(
                &mut self,
                _: &crate::hardware::HardwareCall,
            ) -> Result<crate::hardware::AdapterReply, EvalError> {
                panic!("invalid timing must fail before hardware calls")
            }
        }
        let loaded = mini();
        let log = consistent_log();
        let mut scenario = Scenario::from_toml_str(
            "mode = \"function\"\ntarget = \"Demo.Update\"\nduration_s = 0.1\nbase_rate_hz = 10.0",
        )
        .unwrap();
        for duration in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MAX] {
            scenario.duration_s = duration;
            assert!(run(&loaded, &scenario).is_err());
            assert!(run_with_adapter(&loaded, &scenario, &mut NoCalls).is_err());
            let cfg = CounterfactualCfg {
                duration_s: duration,
                base_rate_hz: 10.0,
            };
            assert!(run_counterfactual(&loaded, &log, &[], &cfg).is_err());
            assert!(
                run_counterfactual_with_adapter(&loaded, &log, &[], &cfg, &mut NoCalls).is_err()
            );
        }
        scenario.duration_s = 0.1;
        for rate in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            scenario.base_rate_hz = rate;
            for mode in [
                RunMode::Function("Demo.Update".into()),
                RunMode::Cone("Demo.Output".into()),
                RunMode::WholeProject,
            ] {
                scenario.mode = mode;
                assert!(run(&loaded, &scenario).is_err());
                assert!(run_with_adapter(&loaded, &scenario, &mut NoCalls).is_err());
            }
            let cfg = CounterfactualCfg {
                duration_s: 0.1,
                base_rate_hz: rate,
            };
            assert!(run_counterfactual(&loaded, &log, &[], &cfg).is_err());
            assert!(
                run_counterfactual_with_adapter(&loaded, &log, &[], &cfg, &mut NoCalls).is_err()
            );
        }
    }

    #[test]
    fn tick_count_spans_half_open_interval() {
        assert_eq!(tick_count(1.0, 100.0).unwrap(), 100);
        assert_eq!(tick_count(0.5, 100.0).unwrap(), 50);
        assert_eq!(tick_count(0.0, 100.0).unwrap(), 0);
    }

    #[test]
    fn single_function_run_computes_output_each_tick() {
        let loaded = mini();
        // Demo.Update: Output = Speed * Gain. Speed=20, Gain=2.5 -> 50 each tick.
        let toml = r#"
mode = "function"
target = "Demo.Update"
duration_s = 0.05
base_rate_hz = 100.0

[[inputs]]
channel = "Root.Demo.Speed"
const = 20.0

[[inputs]]
channel = "Root.Demo.Gain"
const = 2.5
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("run succeeds");

        // 0.05s at 100Hz = 5 ticks.
        assert_eq!(trace.time.len(), 5);
        let out = trace
            .channels
            .get("Root.Demo.Output")
            .expect("Output recorded");
        assert_eq!(out.len(), 5);
        assert!(out.iter().all(|v| *v == Value::m1_float(50.0)), "{out:?}");
    }

    #[test]
    fn single_function_integral_accumulates_over_ticks() {
        // The integral fixture: Total = Integral.Normal(Rate, ...). With a
        // constant Rate = 2.0 and dt = 0.1 s, trapezoidal accumulation gives
        // 0, 0.2, 0.4, 0.6, 0.8 over the first five ticks (first tick seeds 0).
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/integral");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("integral fixture loads");

        let toml = r#"
mode = "function"
target = "Acc.Update"
duration_s = 0.5
base_rate_hz = 10.0

[[inputs]]
channel = "Root.Acc.Rate"
const = 2.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("integral run succeeds");

        let total = trace
            .channels
            .get("Root.Acc.Total")
            .expect("Total recorded");
        assert_eq!(total.len(), 5);
        let got: Vec<f64> = total
            .iter()
            .map(|v| match v {
                Value::M1(M1Scalar::FloatingPoint(x)) => f64::from(*x),
                other => panic!("expected float, got {other:?}"),
            })
            .collect();
        let expected = [0.0, 0.2, 0.4, 0.6, 0.8];
        for (g, e) in got.iter().zip(expected.iter()) {
            assert!((g - e).abs() < 1e-6, "got {got:?}, expected {expected:?}");
        }
    }

    #[test]
    fn single_function_calls_user_helper_inline() {
        // The userfn fixture: Caller.Update runs `Output = Helper.Compute(Input)`,
        // and the helper (a FuncUserParam, `<Param x>`, body `Out = In.x * 2.0`)
        // is executed inline. With Input = 4, Output = 8 each tick — proving the
        // call binds In.x, runs the helper body, and reads its Out return.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/userfn");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("userfn fixture loads");

        let toml = r#"
mode = "function"
target = "Caller.Update"
duration_s = 0.03
base_rate_hz = 100.0

[[inputs]]
channel = "Root.Caller.Input"
const = 4.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("userfn run succeeds");

        assert_eq!(trace.time.len(), 3);
        let out = trace
            .channels
            .get("Root.Caller.Output")
            .expect("Output recorded");
        assert!(out.iter().all(|v| *v == Value::m1_float(8.0)), "{out:?}");
    }

    #[test]
    fn cone_runs_upstream_chain_in_topological_order() {
        // Cone fixture: Producer (Z.Producer.m1scr) writes Mid = Raw + 1; Consumer
        // (B.Consumer.m1scr) writes Final = Mid * 10. Targeting Final must pull in
        // both and run the producer first — even though it sorts AFTER the consumer
        // by filename. With Raw = 4: Mid = 5, Final = 50.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cone");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("cone fixture loads");

        let toml = r#"
mode = "cone"
target = "Root.Chain.Final"
duration_s = 0.02
base_rate_hz = 100.0

[[inputs]]
channel = "Root.Chain.Raw"
const = 4.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        let trace = run(&loaded, &scenario).expect("cone run succeeds");

        assert_eq!(trace.time.len(), 2);
        let final_col = trace
            .channels
            .get("Root.Chain.Final")
            .expect("Final recorded");
        assert!(
            final_col.iter().all(|v| *v == Value::m1_float(50.0)),
            "{final_col:?}"
        );
        // The intermediate channel is computed and recorded too.
        let mid = trace.channels.get("Root.Chain.Mid").expect("Mid recorded");
        assert!(mid.iter().all(|v| *v == Value::m1_float(5.0)), "{mid:?}");
    }

    #[test]
    fn cone_target_with_no_writer_fails_loud() {
        // Raw has no in-project writer; targeting it as a computed channel must
        // fail loud rather than silently produce an empty schedule.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cone");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("cone fixture loads");
        let toml = r#"
mode = "cone"
target = "Root.Chain.Raw"
duration_s = 0.01
base_rate_hz = 100.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        match run(&loaded, &scenario) {
            Err(EvalError::UnresolvedSymbol { .. }) => {}
            other => panic!("expected UnresolvedSymbol, got {other:?}"),
        }
    }

    #[test]
    fn topo_order_orders_dependency_before_dependent() {
        let mut nodes = BTreeSet::new();
        nodes.insert("consumer".to_string());
        nodes.insert("producer".to_string());
        // producer must precede consumer.
        let edges = vec![("producer".to_string(), "consumer".to_string())];
        let order = topo_order(&nodes, &edges);
        assert_eq!(order, vec!["producer".to_string(), "consumer".to_string()]);
    }

    #[test]
    fn topo_order_handles_a_cycle_by_appending_unscheduled() {
        let mut nodes = BTreeSet::new();
        nodes.insert("a".to_string());
        nodes.insert("b".to_string());
        // a -> b and b -> a: a true cycle, nothing has indegree 0.
        let edges = vec![
            ("a".to_string(), "b".to_string()),
            ("b".to_string(), "a".to_string()),
        ];
        let order = topo_order(&nodes, &edges);
        // Both still appear (best-effort ordering, fail-soft), in sorted order.
        assert_eq!(order.len(), 2);
        assert!(order.contains(&"a".to_string()));
        assert!(order.contains(&"b".to_string()));
    }

    #[test]
    fn unknown_function_target_fails_loud() {
        let loaded = mini();
        let toml = r#"
mode = "function"
target = "No.Such.Function"
duration_s = 0.01
base_rate_hz = 100.0
"#;
        let scenario = Scenario::from_toml_str(toml).unwrap();
        match run(&loaded, &scenario) {
            Err(EvalError::UnresolvedSymbol { .. }) => {}
            other => panic!("expected UnresolvedSymbol, got {other:?}"),
        }
    }

    fn counterfactual() -> Loaded {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/counterfactual");
        load(&dir.join("Project.m1prj"), None).expect("counterfactual fixture loads")
    }

    fn serial_fixture() -> Loaded {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/serial");
        load(&dir.join("Project.m1prj"), None).expect("serial fixture loads")
    }

    /// The `fn_symbol` path of each scheduled function in a cone, in order — the
    /// load-bearing observable for the downstream-cone tests.
    fn cone_fn_symbols(cone: &[Scheduled<'_>]) -> Vec<String> {
        cone.iter()
            .map(|s| s.fn_symbol.clone().expect("scheduled fn has a symbol"))
            .collect()
    }

    #[test]
    fn downstream_cone_from_sensor_recomputes_a_then_b_excludes_unrelated() {
        // Override Sensor: stage A reads Sensor (writes Mid), stage B reads Mid
        // (writes Out). The forward cone is therefore [A, B] in that order — even
        // though A's filename (Z.A) sorts AFTER B's (B.B). The unrelated stage C
        // (writes Other, reads nothing in the chain) is excluded.
        let loaded = counterfactual();
        let cone =
            build_downstream_cone(&loaded, &["Root.CF.Sensor".to_string()]).expect("cone builds");
        assert_eq!(
            cone_fn_symbols(&cone),
            vec!["Root.CF.A".to_string(), "Root.CF.B".to_string()],
            "Sensor override recomputes A then B, never C",
        );
    }

    #[test]
    fn downstream_cone_from_mid_recomputes_only_b() {
        // Overriding the intermediate channel Mid recomputes only its readers'
        // chain: B (reads Mid) and nothing further. A (which *writes* Mid) is not
        // in the cone — its output is being overridden, so it must not run.
        let loaded = counterfactual();
        let cone =
            build_downstream_cone(&loaded, &["Root.CF.Mid".to_string()]).expect("cone builds");
        assert_eq!(
            cone_fn_symbols(&cone),
            vec!["Root.CF.B".to_string()],
            "Mid override recomputes only B",
        );
    }

    #[test]
    fn downstream_cone_of_a_leaf_with_no_reader_fails_loud() {
        // Result is a leaf: no function in the project reads it, so overriding it
        // has nothing downstream to recompute. That is a user error worth surfacing
        // — fail loud rather than return an empty (silently no-op) cone.
        let loaded = counterfactual();
        match build_downstream_cone(&loaded, &["Root.CF.Result".to_string()]) {
            Err(EvalError::UnresolvedSymbol { .. }) => {}
            Err(other) => {
                panic!("expected UnresolvedSymbol for a no-reader override, got {other:?}")
            }
            Ok(cone) => panic!(
                "expected fail-loud for a no-reader override, got cone {:?}",
                cone_fn_symbols(&cone)
            ),
        }
    }

    #[test]
    fn downstream_cone_multiple_overrides_union_their_readers() {
        // Two overrides at once (Sensor and the unrelated Other). Sensor pulls in
        // A then B; Other has a writer (C) but no in-project reader, so it
        // contributes nothing — the union is still exactly [A, B], proving the
        // multi-override seed unions readers without spuriously dragging in C.
        let loaded = counterfactual();
        let cone = build_downstream_cone(
            &loaded,
            &["Root.CF.Sensor".to_string(), "Root.CF.Other".to_string()],
        )
        .expect("cone builds");
        assert_eq!(
            cone_fn_symbols(&cone),
            vec!["Root.CF.A".to_string(), "Root.CF.B".to_string()],
        );
    }

    // ---- P3-B Task 6: counterfactual run (log ground truth + cone recompute) ----

    use crate::log::LogMeta;

    /// A synthetic [`Log`] over the counterfactual fixture whose `Sensor`/`Mid`/
    /// `Result`/`Other` series are *mutually consistent*: `Mid = Sensor*2`,
    /// `Result = Mid+1`, `Other = 42`. `Sensor` ramps 10 → 20 → 30 across three
    /// keyframes so a downstream recompute is observably different from the logged
    /// pass-through. This is the ground truth a counterfactual replays against.
    fn consistent_log() -> Log {
        let series = |channel: &str, vals: &[f64]| InputSeries {
            channel: channel.to_string(),
            kind: InputKind::Series(
                vals.iter()
                    .enumerate()
                    .map(|(i, v)| (i as f64 * 0.01, Value::m1_float(*v as f32)))
                    .collect(),
            ),
        };
        let sensor = [10.0, 20.0, 30.0];
        let mid: Vec<f64> = sensor.iter().map(|s| s * 2.0).collect();
        let result: Vec<f64> = mid.iter().map(|m| m + 1.0).collect();
        let channels = vec![
            series("Root.CF.Sensor", &sensor),
            series("Root.CF.Mid", &mid),
            series("Root.CF.Result", &result),
            series("Root.CF.Other", &[42.0, 42.0, 42.0]),
        ];
        let channel_count = channels.len();
        Log {
            channels,
            meta: LogMeta {
                source: "synthetic-consistent".to_string(),
                duration_s: 0.02,
                channel_count,
                units: BTreeMap::new(),
            },
        }
    }

    #[test]
    fn counterfactual_serial_override_does_not_run_startup_port_initialization() {
        let loaded = serial_fixture();
        // Tx Offset selects only the Transmit function downstream, and that
        // function does not call PortInit. Any initialized port here would have
        // leaked from the whole-project startup schedule.
        let channels = vec![InputSeries {
            channel: "Root.Serial Test.Tx Offset".to_string(),
            kind: InputKind::Const(Value::m1_integer(0)),
        }];
        let log = Log {
            meta: LogMeta {
                source: "synthetic-serial-counterfactual".to_string(),
                duration_s: 0.01,
                channel_count: channels.len(),
                units: BTreeMap::new(),
            },
            channels,
        };
        let overrides = vec![
            Override::parse("Root.Serial Test.Tx Offset=Serial.Receive(Serial.GetHandle(true), 0)")
                .expect("serial override expression parses"),
        ];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.01,
        };

        let error = run_counterfactual(&loaded, &log, &overrides, &cfg)
            .expect_err("counterfactual mode must not borrow whole-project startup state");
        assert_eq!(
            error.root_cause(),
            &EvalError::BadCall {
                detail: "Serial.Receive: port 0 is not initialized; call Serial.PortInit first"
                    .to_string(),
            }
        );
        assert_eq!(
            error.to_string(),
            "bad call: Serial.Receive: port 0 is not initialized; call Serial.PortInit first"
        );
    }

    #[test]
    fn counterfactual_serial_rejects_a_logged_handle_after_in_cone_port_setup() {
        let loaded = serial_fixture();
        let channels = vec![
            InputSeries {
                channel: "Root.Serial Test.Counterfactual Gate".to_string(),
                kind: InputKind::Const(Value::m1_integer(1)),
            },
            InputSeries {
                channel: "Root.Serial Test.Handle A".to_string(),
                kind: InputKind::Const(Value::m1_unsigned(77)),
            },
        ];
        let log = Log {
            meta: LogMeta {
                source: "synthetic-serial-counterfactual".to_string(),
                duration_s: 0.01,
                channel_count: channels.len(),
                units: BTreeMap::new(),
            },
            channels,
        };
        let overrides = vec![
            Override::parse("Root.Serial Test.Handle A=Root.Serial Test.Handle A")
                .expect("identity override parses"),
        ];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.01,
        };

        let error = run_counterfactual(&loaded, &log, &overrides, &cfg)
            .expect_err("a logged number is not a handle from the fresh virtual adapter");
        assert_eq!(
            error.root_cause(),
            &EvalError::BadCall {
                detail:
                    "Serial.Receive: invalid handle 77; handles are nonzero and owned by this run"
                        .to_string(),
            }
        );
        assert_eq!(
            error.to_string(),
            "in Serial Test.Counterfactual Receive.m1scr at t = 0.000 s: bad call: Serial.Receive: invalid handle 77; handles are nonzero and owned by this run"
        );
    }

    #[test]
    fn counterfactual_keeps_can_events_and_starts_each_run_with_fresh_can_state() {
        let loaded = counterfactual();
        let log = consistent_log();
        let overrides = vec![
            Override::parse("Root.CF.Sensor=Can Tx()")
                .expect("CAN helper override expression parses"),
        ];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.01,
        };

        let first = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("first CAN CF run");
        let second =
            run_counterfactual(&loaded, &log, &overrides, &cfg).expect("second CAN CF run");
        for trace in [&first, &second] {
            assert_eq!(trace.can.len(), 1, "override CAN event is retained");
            let event = &trace.can[0];
            assert_eq!(event.direction, crate::trace::CanTransferDirection::Tx);
            assert_eq!(event.bus, 0);
            assert_eq!(event.frame_id, 0x123);
            assert_eq!(event.bytes, [42]);
            assert_eq!(event.handle, Some(1), "fresh run allocates handle one");
            assert_eq!(event.message, None);
        }
        assert_eq!(first.can, second.can, "separate runs are deterministic");
    }

    fn floats(trace: &Trace, channel: &str) -> Vec<f64> {
        trace
            .channels
            .get(channel)
            .unwrap_or_else(|| panic!("channel {channel:?} present"))
            .iter()
            .map(|v| match v {
                Value::M1(M1Scalar::FloatingPoint(x)) => f64::from(*x),
                other => panic!("expected float in {channel:?}, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn counterfactual_const_override_recomputes_cone_and_holds_the_rest() {
        // Override Sensor to a constant 100. Its downstream cone is [A, B], so
        // Mid (= Sensor*2) and Result (= Mid+1) recompute from the overridden
        // Sensor; the unrelated Other and every non-cone logged channel pass
        // through at their logged values.
        let loaded = counterfactual();
        let log = consistent_log();
        let overrides = vec![Override::parse("Root.CF.Sensor=100.0").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.03,
        };
        let trace = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("cf runs");

        // (a) the time grid matches the requested duration at the base rate.
        assert_eq!(trace.time.len(), 3, "0.03 s @ 100 Hz = 3 ticks");

        // (b) Mid and Result are recomputed from the OVERRIDDEN Sensor (100), not
        //     the logged Mid/Result: Mid = 100*2 = 200, Result = 200+1 = 201 every
        //     tick — proving the cone recomputes from the override, not the log.
        assert_eq!(floats(&trace, "Root.CF.Sensor"), vec![100.0, 100.0, 100.0]);
        assert_eq!(floats(&trace, "Root.CF.Mid"), vec![200.0, 200.0, 200.0]);
        assert_eq!(floats(&trace, "Root.CF.Result"), vec![201.0, 201.0, 201.0]);

        // (c) Other is unrelated to the override cone: it passes through at its
        //     logged value (42) — C never runs in the cone.
        assert_eq!(floats(&trace, "Root.CF.Other"), vec![42.0, 42.0, 42.0]);
    }

    #[test]
    fn counterfactual_preserves_declared_function_rates() {
        // The cfrate fixture schedules Root.CR.Slow at 10 Hz. A counterfactual
        // replay over a 100 Hz log must still run it at 10 Hz — every 10th base
        // tick, with dt = 0.1 s — not once per base tick at dt = 0.01 s. The old
        // implementation assigned every cone function the counterfactual base
        // rate, so slow state machines/integrators ran 10x too often.
        //
        // Slow Ramp is a trapezoidal Integral.Normal of the constant 1: run k
        // holds dt*k, so over a 1 s replay at 10 Hz it ends at 0.1*9 = 0.9 with
        // exactly 9 plateau transitions (10 runs). The base-rate bug would end
        // at 0.01*99 = 0.99 with 99 transitions.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cfrate");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("cfrate fixture loads");
        let n = 100;
        let sensor = InputSeries {
            channel: "Root.CR.Sensor".to_string(),
            kind: InputKind::Series(
                (0..n)
                    .map(|i| (i as f64 * 0.01, Value::m1_float(5.0)))
                    .collect(),
            ),
        };
        let log = Log {
            channels: vec![sensor],
            meta: LogMeta {
                source: "synthetic-cfrate".to_string(),
                duration_s: 1.0,
                channel_count: 1,
                units: BTreeMap::new(),
            },
        };
        let overrides = vec![Override::parse("Root.CR.Sensor=7.0").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 1.0,
        };
        let trace = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("cf runs");

        assert_eq!(trace.time.len(), 100, "1 s @ 100 Hz base grid");
        let ramp = floats(&trace, "Root.CR.Slow Ramp");
        let transitions = ramp.windows(2).filter(|w| w[1] != w[0]).count();
        assert_eq!(
            transitions, 9,
            "10 Hz function runs 10 times over 1 s (9 ramp transitions), got {transitions}"
        );
        let last = *ramp.last().unwrap();
        assert!(
            (last - 0.9).abs() < 1e-6,
            "dt = 0.1 s per run: final ramp 0.9, got {last}"
        );
        // The cone recompute itself still applies every run: Slow Echo reflects
        // the overridden Sensor, held between runs.
        let echo = floats(&trace, "Root.CR.Slow Echo");
        assert!(
            echo.iter().all(|v| *v == 14.0),
            "Slow Echo = overridden Sensor * 2 on every tick (held between runs)"
        );
    }

    #[test]
    fn counterfactual_base_that_cannot_represent_a_cone_rate_is_rejected() {
        // A counterfactual base the cone's declared rate does not divide exactly
        // must fail loud, mirroring the whole-project scheduler's exactness rule.
        // 25 Hz cannot represent the 10 Hz function (25/10 = 2.5).
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cfrate");
        let loaded = load(&dir.join("Project.m1prj"), None).expect("cfrate fixture loads");
        let sensor = InputSeries {
            channel: "Root.CR.Sensor".to_string(),
            kind: InputKind::Series(vec![(0.0, Value::m1_float(5.0))]),
        };
        let log = Log {
            channels: vec![sensor],
            meta: LogMeta {
                source: "synthetic-cfrate".to_string(),
                duration_s: 1.0,
                channel_count: 1,
                units: BTreeMap::new(),
            },
        };
        let overrides = vec![Override::parse("Root.CR.Sensor=7.0").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 25.0,
            duration_s: 1.0,
        };
        let err = run_counterfactual(&loaded, &log, &overrides, &cfg)
            .expect_err("25 Hz base with a 10 Hz cone function must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("25") && msg.contains("cannot schedule"),
            "error names the base and the exactness failure: {msg}"
        );
    }

    #[test]
    fn counterfactual_no_op_const_reproduces_the_logged_cone() {
        // Pinning Sensor to its first logged value (10) with a consistent log: the
        // cone recomputes Mid/Result from 10, matching the first logged keyframe.
        // The load-bearing no-op invariant is exercised in full at the integration
        // level (Task 9); here we sanity-check that a constant equal to the logged
        // value reproduces the logged downstream series for the held region.
        let loaded = counterfactual();
        let log = consistent_log();
        // Override Sensor to a constant 10 (its t=0 logged value).
        let overrides = vec![Override::parse("Root.CF.Sensor=10.0").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.01,
        };
        let trace = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("cf runs");
        // At t=0 the logged Sensor is 10, so Mid=20, Result=21 — the logged values.
        assert_eq!(floats(&trace, "Root.CF.Mid"), vec![20.0]);
        assert_eq!(floats(&trace, "Root.CF.Result"), vec![21.0]);
    }

    #[test]
    fn counterfactual_seeds_non_cone_channels_from_the_log() {
        // Override the intermediate Mid: its cone is just [B] (Result = Mid+1).
        // With Mid pinned to 7, Result = 8. Sensor (upstream of the override, NOT
        // in the cone) and Other both pass through at their logged values — proving
        // every non-cone logged channel is seeded as ground truth.
        let loaded = counterfactual();
        let log = consistent_log();
        let overrides = vec![Override::parse("Root.CF.Mid=7.0").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.01,
        };
        let trace = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("cf runs");
        // Result recomputed from the overridden Mid.
        assert_eq!(floats(&trace, "Root.CF.Result"), vec![8.0]);
        // Mid holds the override; Sensor and Other hold their logged t=0 values.
        assert_eq!(floats(&trace, "Root.CF.Mid"), vec![7.0]);
        assert_eq!(floats(&trace, "Root.CF.Sensor"), vec![10.0]);
        assert_eq!(floats(&trace, "Root.CF.Other"), vec![42.0]);
    }

    #[test]
    fn counterfactual_default_duration_is_the_log_duration() {
        // With duration_s = 0 (the "auto" sentinel) the run spans the log's own
        // duration (0.02 s here -> at 100 Hz, ticks at t = 0.00 and 0.01, i.e. the
        // half-open [0, 0.02) interval = 2 ticks).
        let loaded = counterfactual();
        let log = consistent_log();
        let overrides = vec![Override::parse("Root.CF.Sensor=5").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.0,
        };
        let trace = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("cf runs");
        assert_eq!(
            trace.time.len(),
            2,
            "default duration = log.duration_s (0.02)"
        );
    }

    #[test]
    fn counterfactual_no_override_reproduces_log() {
        // The documented no-op invariant: `--log` with NO `--override` reproduces
        // the logged series verbatim and the changed-channel set is empty. With no
        // overrides there is no downstream cone to build, so nothing recomputes —
        // every logged channel passes through at its logged value. (Regression:
        // this used to fail loud with `no function reads override channel(s) []`.)
        let loaded = counterfactual();
        let log = consistent_log();
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.03,
        };
        let trace = run_counterfactual(&loaded, &log, &[], &cfg).expect("no-op cf runs");

        // Every logged channel is reproduced verbatim at its logged keyframes.
        assert_eq!(floats(&trace, "Root.CF.Sensor"), vec![10.0, 20.0, 30.0]);
        assert_eq!(floats(&trace, "Root.CF.Mid"), vec![20.0, 40.0, 60.0]);
        assert_eq!(floats(&trace, "Root.CF.Result"), vec![21.0, 41.0, 61.0]);
        assert_eq!(floats(&trace, "Root.CF.Other"), vec![42.0, 42.0, 42.0]);

        // The changed-channel set is empty: the counterfactual trace equals the log
        // sampled on the same grid, so no channel moved.
        let log_inputs = canonicalise(&log.channels, &loaded, None, None);
        for (path, series) in &log_inputs {
            let cf = floats(&trace, path);
            for (i, value) in cf.iter().enumerate() {
                let t = i as f64 / cfg.base_rate_hz;
                let logged = match series.sample(t) {
                    Value::M1(M1Scalar::FloatingPoint(x)) => f64::from(x),
                    other => panic!("expected float in log {path:?}, got {other:?}"),
                };
                assert_eq!(*value, logged, "channel {path:?} unchanged at tick {i}");
            }
        }
    }

    #[test]
    fn counterfactual_no_reader_override_fails_loud() {
        // Overriding a leaf channel nothing reads (Result) has no downstream cone
        // to recompute — the override would have no effect. Fail loud (mirrors the
        // build_downstream_cone fail-loud).
        let loaded = counterfactual();
        let log = consistent_log();
        let overrides = vec![Override::parse("Root.CF.Result=999.0").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.01,
        };
        match run_counterfactual(&loaded, &log, &overrides, &cfg) {
            Err(EvalError::UnresolvedSymbol { .. }) => {}
            other => panic!("expected fail-loud for a no-reader override, got {other:?}"),
        }
    }

    #[test]
    fn counterfactual_expr_override_reads_the_logged_value() {
        // An expression override `Sensor = Sensor * 1.05` reads the LOGGED Sensor at
        // each tick (seeded just before the override is applied), not a circular
        // reference to the override in progress. At t=0 the logged Sensor is 10, so
        // the override pins Sensor = 10.5; the cone recomputes Mid = 21, Result = 22.
        let loaded = counterfactual();
        let log = consistent_log();
        let overrides =
            vec![Override::parse("Root.CF.Sensor=Root.CF.Sensor * 1.05").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.01,
        };
        let trace = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("expr cf runs");
        assert_eq!(floats(&trace, "Root.CF.Sensor"), vec![10.5]);
        assert_eq!(floats(&trace, "Root.CF.Mid"), vec![21.0]);
        assert_eq!(floats(&trace, "Root.CF.Result"), vec![22.0]);
    }

    #[test]
    fn counterfactual_is_deterministic() {
        // Same log + same overrides -> identical trace (no wall-clock, no RNG).
        let loaded = counterfactual();
        let log = consistent_log();
        let overrides = vec![Override::parse("Root.CF.Sensor=12.5").expect("parses")];
        let cfg = CounterfactualCfg {
            base_rate_hz: 100.0,
            duration_s: 0.03,
        };
        let a = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("run a");
        let b = run_counterfactual(&loaded, &log, &overrides, &cfg).expect("run b");
        assert_eq!(a.time, b.time);
        assert_eq!(a.channels, b.channels);
    }
}
