// SPDX-License-Identifier: GPL-3.0-or-later
//! The `m1-eval` command-line interface: a thin shell over the [`Engine`].
//!
//! Loads a project and evaluates a scenario, replays a log, prints static
//! coverage, or runs one or more self-contained conformance fixtures. The heavy
//! lifting lives in the library. This binary parses arguments, wires them to the
//! engine or conformance runner, and maps results onto the shared toolchain
//! exit-code contract.
//!
//! ## Exit codes (shared toolchain contract, see `m1-tools/docs/cli.md`)
//!
//! - `0`: success; the run produced a trace, the coverage report printed, or
//!   every conformance fixture passed.
//! - `1`: the engine ran and has something to report; a project that would not
//!   load, a scenario or fixture that would not parse, a fixture integrity or
//!   comparison failure, or an evaluation error (a fail-loud `EvalError`).
//! - `2`: a usage error; an unrecognised flag, or arguments that do not name a
//!   runnable action (no resolvable project, or no scenario, log, coverage, or
//!   conformance action).
//!
//! Counterfactual replay is supported: `--log` attaches a recorded MoTeC log
//! (CSV, or `.ld` with `--features ld`) as ground truth, `--override CH=expr`
//! (repeatable) replaces channels, only their downstream cone recomputes, and
//! `--diff` writes the per-channel logged-vs-counterfactual delta.

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use m1_eval::{
    ConformanceOptions, Engine, EvalError, ExecutionCoverage, InputSeries, RunMode, RunOptions,
    Scenario, ScenarioFile, run_conformance_suite,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;

#[path = "m1_eval/extract.rs"]
mod extract;

#[derive(Debug, Subcommand)]
enum Command {
    /// Save selected inputs from a log window as a local, replayable scenario.
    Extract(extract::ExtractArgs),
}

/// Stepped, deterministic evaluator for MoTeC M1 scripts.
///
/// The three run-mode overrides (`--function`, `--target`, `--whole-project`)
/// are mutually exclusive — at most one selects how to drive the run. clap's
/// `ArgGroup` enforces this, exiting `2` (usage error) when more than one is
/// given, before the engine loads anything.
#[derive(Parser, Debug)]
#[command(
    name = "m1-eval",
    version,
    args_conflicts_with_subcommands = true,
    about = "Stepped, deterministic evaluator for MoTeC M1 scripts"
)]
#[command(group(
    ArgGroup::new("mode_override")
        .args(["function", "target", "whole_project"])
        .multiple(false)
))]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Print a versioned JSON list of supported evaluator features and exit.
    /// Takes no other arguments and does not discover or load a project.
    #[arg(long, exclusive = true)]
    capabilities: bool,

    /// Run a typed conformance fixture. Repeat to run a suite. Each fixture
    /// carries its own project paths, hashes, tick grid, and expected values.
    #[arg(
        long,
        value_name = "FIXTURE",
        conflicts_with_all = [
            "project",
            "config",
            "scenario",
            "function",
            "target",
            "whole_project",
            "allow_default_inputs",
            "out",
            "coverage",
            "execution_coverage",
            "log",
            "overrides",
            "diff"
        ]
    )]
    conformance: Vec<PathBuf>,

    /// Fail a conformance suite that contains no passing M1 Sim capture.
    /// Ordinary CI omits this flag and runs the committed synthetic fixtures.
    #[arg(long, requires = "conformance")]
    require_m1_sim_capture: bool,

    /// Project.m1prj (defaults to the nearest one upward, or $M1_PROJECT).
    #[arg(long)]
    project: Option<PathBuf>,

    /// Calibration file (.m1cfg) supplying parameter values and table cells.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Scenario file (TOML or JSON) describing how to drive the run.
    #[arg(long)]
    scenario: Option<PathBuf>,

    /// Override the scenario's mode: run this single function each tick.
    /// Mutually exclusive with --target and --whole-project.
    #[arg(long)]
    function: Option<String>,

    /// Override the scenario's mode: run this target channel's dependency cone.
    /// Mutually exclusive with --function and --whole-project.
    #[arg(long)]
    target: Option<String>,

    /// Override the scenario's mode: run the whole-project multi-rate scheduler.
    /// Each periodic function runs on the base ticks where it is due. Mutually
    /// exclusive with --function and --target.
    #[arg(long)]
    whole_project: bool,

    /// Whole-project mode: substitute type-correct startup defaults for
    /// unseeded channel reads instead of failing loud. Every substitution is
    /// reported on stderr (channel, value, first reading script). Strict
    /// fail-loud is the default.
    #[arg(long)]
    allow_default_inputs: bool,

    /// Reject linked project sources, unknown scenario fields and unresolved
    /// inputs, overrides and initial values. Replay permits unrelated columns.
    #[arg(long, conflicts_with = "conformance")]
    strict_inputs: bool,

    /// Replace a scenario input for one run. Repeat PATH=JSON_VALUE or
    /// PATH={"series":[[seconds,value],...]}. No file is modified.
    #[arg(
        long,
        value_name = "PATH=JSON",
        requires = "scenario",
        conflicts_with = "log"
    )]
    set_input: Vec<String>,

    /// JSON output shape. Aligned traces contain one entry per base tick
    /// and include source and input diagnostics. CSV is always aligned.
    #[arg(long, value_enum, conflicts_with_all=["coverage","conformance"])]
    trace_format: Option<TraceFormat>,

    /// Include execution-ordered reads, writes, decisions, operator state and
    /// expression dependencies. Implies aligned JSON. Can include project data.
    #[arg(long, conflicts_with_all = ["coverage", "conformance"])]
    debug_trace: bool,

    /// Where to write the trace. Format is inferred from the extension
    /// (.json or .csv); without --out the trace prints to stdout as JSON.
    #[arg(long)]
    out: Option<PathBuf>,

    /// Print the coverage report (which constructs/builtins are supported,
    /// assumed, stubbed, or unsupported) instead of, or alongside, running.
    #[arg(long)]
    coverage: bool,

    /// Count script entries and decision outcomes for a scenario or log replay.
    /// Write a separate JSON report to a new file.
    #[arg(long, value_name = "PATH")]
    execution_coverage: Option<PathBuf>,

    /// Counterfactual replay: a recorded MoTeC log (CSV, or .ld with
    /// `--features ld`) held as ground truth. Triggers a counterfactual run.
    #[arg(long)]
    log: Option<PathBuf>,

    /// A counterfactual channel override `CHANNEL=value-or-expression` (repeatable).
    /// The channel is pinned to the constant or expression each tick; only its
    /// downstream cone recomputes. Requires --log.
    #[arg(long = "override", requires = "log")]
    overrides: Vec<String>,

    /// Where to write the counterfactual diff (per-channel logged-vs-counterfactual
    /// delta). Format inferred from the extension (.json or .csv). Requires --log.
    #[arg(long, requires = "log")]
    diff: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
enum TraceFormat {
    Legacy,
    Aligned,
}

/// The output format for a written trace, inferred from the `--out` extension.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutFormat {
    Json,
    Csv,
}

/// Resolve the project path: explicit `--project`, then `$M1_PROJECT`, then the
/// nearest `Project.m1prj` upward from the cwd. Mirrors `m1-doc`.
fn resolve_project(arg: Option<PathBuf>) -> std::io::Result<Option<PathBuf>> {
    if let Some(p) = arg.or_else(|| std::env::var_os("M1_PROJECT").map(PathBuf::from)) {
        return Ok(Some(p));
    }
    let mut dir = std::env::current_dir()?;
    loop {
        let mut candidates = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_name().eq_ignore_ascii_case("Project.m1prj") && entry.path().is_file() {
                candidates.push(entry.path());
            }
        }
        if candidates.len() > 1 {
            return Err(std::io::Error::other(format!(
                "multiple project markers in {}",
                dir.display()
            )));
        }
        if let Some(project) = candidates.pop() {
            return Ok(Some(project));
        }
        if !dir.pop() {
            return Ok(None);
        }
    }
}

/// Infer the trace format from an output path's extension. `.csv` → CSV; anything
/// else (including `.json` and no extension) → JSON.
fn format_for(out: &Path) -> OutFormat {
    match out.extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("csv") => OutFormat::Csv,
        _ => OutFormat::Json,
    }
}

/// Read and parse a scenario file, picking the parser by extension (`.json` →
/// JSON, otherwise TOML). Returns a usage-style message string on read failure so
/// `main` can decide the exit code.
fn load_scenario(path: &Path, strict: bool) -> Result<ScenarioFile, String> {
    let body = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let is_json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let parsed = match (is_json, strict) {
        (true, true) => ScenarioFile::from_json_strict(&body),
        (true, false) => ScenarioFile::from_json_str(&body),
        (false, true) => ScenarioFile::from_toml_strict(&body),
        (false, false) => ScenarioFile::from_toml_str(&body),
    };
    parsed.map_err(|e| format!("{}: {e}", path.display()))
}

/// Apply a `--function`/`--target`/`--whole-project` mode override to a scenario,
/// if one was given. The CLI flag wins over the scenario file's `mode`/`target`.
/// At most one of the three can be set (enforced by the clap `ArgGroup`), so the
/// order of these branches is immaterial.
fn apply_mode_override(
    scenario: &mut Scenario,
    function: Option<String>,
    target: Option<String>,
    whole_project: bool,
) {
    if whole_project {
        scenario.mode = RunMode::WholeProject;
    } else if let Some(f) = function {
        scenario.mode = RunMode::Function(f);
    } else if let Some(t) = target {
        scenario.mode = RunMode::Cone(t);
    }
}

/// Select one runner so a request for coverage never evaluates the project twice.
fn evaluate<T>(
    report: Option<&Path>,
    ordinary: impl FnOnce() -> Result<T, EvalError>,
    counted: impl FnOnce() -> Result<(T, ExecutionCoverage), EvalError>,
) -> (T, Option<(&Path, ExecutionCoverage)>) {
    let result = match report {
        Some(path) => counted().map(|(value, counts)| (value, Some((path, counts)))),
        None => ordinary().map(|value| (value, None)),
    };
    result.unwrap_or_else(|error| {
        eprintln!("m1-eval: {error}");
        process::exit(1);
    })
}

/// New clips and reports contain project data. Keep them private on Unix and
/// refuse to replace an existing file or follow a final symlink.
fn write_new(path: &Path, body: &str) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot create file ({e})"))?;
    if let Err(e) = file
        .write_all(body.as_bytes())
        .and_then(|_| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!("cannot write file ({e})"));
    }
    Ok(())
}

/// Reserve the private report before opening the trace or diff. A destination
/// that appears when we create the report is an alias, including through a
/// parent symlink, a dangling final symlink or a case-insensitive filesystem.
fn write_report(
    path: &Path,
    coverage: &ExecutionCoverage,
    outputs: [Option<&Path>; 2],
) -> Result<(), String> {
    let mut missing = Vec::new();
    for output in outputs.into_iter().flatten() {
        if !output.try_exists().map_err(|e| e.to_string())? {
            missing.push(output);
        }
    }
    let mut body = serde_json::to_string_pretty(coverage).map_err(|error| error.to_string())?;
    body.push('\n');
    write_new(path, &body)?;
    if missing.iter().any(|p| p.try_exists().unwrap_or(true)) {
        fs::remove_file(path).map_err(|e| e.to_string())?;
        eprintln!("m1-eval: --execution-coverage needs a separate output path");
        process::exit(2);
    }
    Ok(())
}

fn emit(
    trace: &m1_eval::Trace,
    out: Option<&Path>,
    diff: Option<(&Path, &m1_eval::Diff)>,
    report: Option<(&Path, ExecutionCoverage)>,
    aligned: bool,
) {
    let json = || {
        if aligned {
            trace.to_aligned_json()
        } else {
            trace.to_json()
        }
    };
    if let Some((path, counts)) = &report
        && let Err(error) = write_report(path, counts, [out, diff.map(|(path, _)| path)])
    {
        eprintln!("m1-eval: --execution-coverage {}: {error}", path.display());
        process::exit(1);
    }
    let write = |path: &Path, body: String| {
        // Debug events expose locals and calibration values beyond the
        // ordinary channel trace. Keep debug output private and never
        // replace a scenario, script or existing report by accident.
        let result = if trace.debug_events().is_some() {
            write_new(path, &body)
        } else {
            fs::write(path, body).map_err(|error| error.to_string())
        };
        if let Err(error) = result {
            if let Some((report, _)) = &report {
                let _ = fs::remove_file(report);
            }
            eprintln!("m1-eval: {}: {error}", path.display());
            process::exit(1);
        }
    };
    if let Some(path) = out {
        write(
            path,
            match format_for(path) {
                OutFormat::Json => json(),
                OutFormat::Csv => trace.to_csv(),
            },
        );
    } else {
        println!("{}", json());
    }
    if let Some((path, changes)) = diff {
        write(
            path,
            match format_for(path) {
                OutFormat::Json => changes.to_json(),
                OutFormat::Csv => changes.to_csv(),
            },
        );
    }
}

fn main() {
    let args = Args::parse();

    if args.capabilities {
        let report = serde_json::json!({
            "version": 1,
            "package_version": env!("CARGO_PKG_VERSION"),
            "features": [
                "strict_inputs",
                "aligned_trace",
                "simulation.buses",
                "simulation.sensors",
                "simulation.actuators",
                "simulation.serial_devices",
                "can_buffers",
                "execution_coverage",
                "debug_trace",
            ]
        });
        println!("{report}");
        return;
    }

    if let Some(Command::Extract(options)) = args.command {
        if let Err(error) = extract::run(options) {
            eprintln!("m1-eval extract: {error}");
            process::exit(1);
        }
        return;
    }

    if args.debug_trace
        && (args.trace_format == Some(TraceFormat::Legacy)
            || args
                .out
                .as_deref()
                .is_some_and(|path| format_for(path) == OutFormat::Csv))
    {
        eprintln!("m1-eval: --debug-trace requires aligned JSON output");
        process::exit(2);
    }

    if !args.conformance.is_empty() {
        let options = ConformanceOptions {
            require_m1_sim_capture: args.require_m1_sim_capture,
        };
        match run_conformance_suite(&args.conformance, options) {
            Ok(reports) => {
                for report in &reports {
                    println!(
                        "PASS {} ({} steps, {} assertions, {})",
                        report.name,
                        report.steps_checked,
                        report.assertions_checked,
                        report.provenance
                    );
                }
                println!("conformance: {} fixture(s) passed", reports.len());
            }
            Err(error) => {
                eprintln!("m1-eval: {error}");
                process::exit(1);
            }
        }
        return;
    }

    if let Some(report) = &args.execution_coverage {
        if args.scenario.is_some() == args.log.is_some() {
            eprintln!("m1-eval: --execution-coverage requires exactly one of --scenario or --log");
            process::exit(2);
        }
        if args.out.as_ref() == Some(report) || args.diff.as_ref() == Some(report) {
            eprintln!("m1-eval: --execution-coverage needs a separate output path");
            process::exit(2);
        }
        if report.exists() {
            eprintln!(
                "m1-eval: --execution-coverage {} already exists",
                report.display()
            );
            process::exit(1);
        }
    }

    // Resolve the project; no project at all is a usage error (exit 2).
    let Some(project_path) = resolve_project(args.project).unwrap_or_else(|error| {
        eprintln!("m1-eval: project discovery failed: {error}");
        process::exit(1);
    }) else {
        eprintln!("m1-eval: no Project.m1prj found (pass --project or set $M1_PROJECT)");
        process::exit(2);
    };

    // A run needs something to do: evaluate a scenario, or print coverage. With
    // neither, the invocation is incomplete — a usage error.
    if args.scenario.is_none() && !args.coverage && args.log.is_none() {
        eprintln!(
            "m1-eval: nothing to do (pass --scenario or --log to run, or --coverage to report)"
        );
        process::exit(2);
    }

    // Load the engine. A project/calibration that will not load is a fail-loud
    // run error (exit 1).
    let load = if args.strict_inputs {
        Engine::load_strict
    } else {
        Engine::load
    };
    let mut engine = match load(&project_path, args.config.as_deref()) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("m1-eval: {}: {e}", project_path.display());
            process::exit(1);
        }
    };

    let set_inputs = args
        .set_input
        .iter()
        .map(|text| InputSeries::from_assignment(text))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|err| {
            eprintln!("m1-eval: --set-input: {err}");
            process::exit(2);
        });
    let mut options = RunOptions {
        strict_inputs: args.strict_inputs,
        debug_trace: args.debug_trace,
        set_inputs,
        ..Default::default()
    };
    let aligned = args.debug_trace || args.trace_format == Some(TraceFormat::Aligned);

    // Coverage report (static analysis), if requested.
    if args.coverage {
        print!("{}", engine.coverage().render());
    }

    // Counterfactual replay (--log): hold the log as ground truth, apply the
    // overrides, recompute only the downstream cone, and emit the trace (+ diff).
    if let Some(log_path) = &args.log {
        engine.set_run_options(options);
        if let Err(e) = engine.load_log(log_path) {
            eprintln!("m1-eval: {}: {e}", log_path.display());
            process::exit(1);
        }
        for spec in &args.overrides {
            if let Err(e) = engine.override_channel(spec) {
                eprintln!("m1-eval: --override {spec:?}: {e}");
                process::exit(1);
            }
        }
        let (cf, report) = evaluate(
            args.execution_coverage.as_deref(),
            || engine.run_counterfactual_diff(),
            || engine.run_counterfactual_diff_with_execution_coverage(),
        );
        emit(
            &cf.trace,
            args.out.as_deref(),
            args.diff.as_deref().map(|p| (p, &cf.diff)),
            report,
            aligned,
        );
        return;
    }

    // Evaluate the scenario, if given.
    if let Some(scenario_path) = args.scenario {
        let file = match load_scenario(&scenario_path, args.strict_inputs) {
            Ok(s) => s,
            Err(msg) => {
                eprintln!("m1-eval: {msg}");
                process::exit(1);
            }
        };
        options.simulation = file.simulation;
        engine.set_run_options(options);
        let mut scenario = file.scenario;
        apply_mode_override(
            &mut scenario,
            args.function,
            args.target,
            args.whole_project,
        );
        // The CLI flag is an OR over the scenario's own opt-in — it can enable
        // defaulting, never silently disable what the scenario asked for.
        scenario.allow_default_inputs |= args.allow_default_inputs;

        let (trace, report) = evaluate(
            args.execution_coverage.as_deref(),
            || engine.run(&scenario),
            || engine.run_with_execution_coverage(&scenario),
        );

        // Honest accounting: every input the run GUESSED (type-correct startup
        // default under the explicit opt-in) is reported, not silently absorbed.
        if !trace.defaulted.is_empty() {
            eprintln!(
                "m1-eval: {} unseeded input(s) substituted with startup defaults (--allow-default-inputs):",
                trace.defaulted.len()
            );
            for (path, d) in &trace.defaulted {
                eprintln!(
                    "  {path} = {:?} (first read by {})",
                    d.value, d.first_reader
                );
            }
        }

        emit(&trace, args.out.as_deref(), None, report, aligned);
    }
}
