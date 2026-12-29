// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for the `m1-eval` CLI binary.
//!
//! These drive the compiled binary end-to-end with `assert_cmd` against the
//! synthetic `tests/fixtures/mini` project, asserting the shared toolchain
//! exit-code contract: `0` on a clean run, `1` when the engine ran but reported
//! an evaluation error, `2` on a usage error (bad/missing arguments). They also
//! check that `--out` writes a trace file containing the expected output channel
//! and that `--coverage` prints the static report.

use assert_cmd::Command;
use std::path::{Path, PathBuf};

/// Absolute path to the synthetic mini fixture directory.
fn mini_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
}

/// Absolute path to the synthetic multirate fixture directory (two periodic
/// rate groups plus an On-Startup function), used by the whole-project tests.
fn multirate_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/multirate")
}

/// A whole-project scenario TOML for the multirate fixture: it pins the base
/// tick at 100 Hz and seeds the external `Seed` input. The schedule itself must
/// make `Slow Writer` feed the faster reader on common due ticks.
const WHOLE_PROJECT_SCENARIO: &str = r#"
mode = "whole-project"
duration_s = 0.04
base_rate_hz = 100.0

[[inputs]]
channel = "Root.MR.Seed"
const = 3.0
"#;

/// A scenario TOML that runs the mini `Demo.Update` function for three ticks with
/// a constant speed and the calibrated gain, so `Output = Speed * Gain = 50`.
const SCENARIO: &str = r#"
mode = "function"
target = "Demo.Update"
duration_s = 0.03
base_rate_hz = 100.0

[[inputs]]
channel = "Root.Demo.Speed"
const = 20.0
"#;

/// Write the scenario TOML into a temp dir and return its path (and the dir guard).
fn write_scenario(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("scenario.toml");
    std::fs::write(&path, body).expect("write scenario");
    path
}

/// Absolute path to the synthetic counterfactual fixture (a Sensor -> Mid ->
/// Result chain plus an unrelated Other), used by the counterfactual-replay tests.
fn counterfactual_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/counterfactual")
}

/// A self-consistent CSV log for the counterfactual fixture: Sensor=3 so Mid=6,
/// Result=7, Other=42 (what the scripts compute), held over 0.1 s.
const CF_LOG_CSV: &str = "time,Sensor,Mid,Result,Other\n0,3,6,7,42\n0.1,3,6,7,42\n";

#[test]
fn counterfactual_override_writes_trace_and_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("log.csv");
    std::fs::write(&log, CF_LOG_CSV).expect("write log");
    let out = tmp.path().join("trace.json");
    let diff = tmp.path().join("diff.json");
    let cf = counterfactual_dir();

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(cf.join("Project.m1prj"))
        .arg("--log")
        .arg(&log)
        .arg("--override")
        .arg("Root.CF.Sensor=5")
        .arg("--out")
        .arg(&out)
        .arg("--diff")
        .arg(&diff)
        .assert()
        .success();

    // Overriding Sensor (3 -> 5) recomputes Mid and Result downstream; Other is
    // unrelated and stays at its logged value.
    let diff_body = std::fs::read_to_string(&diff).expect("diff file written");
    assert!(
        diff_body.contains("Root.CF.Mid"),
        "diff missing Mid: {diff_body}"
    );
    assert!(diff_body.contains("Root.CF.Result"), "diff missing Result");
    assert!(
        diff_body.contains("\"changed\":true"),
        "diff should flag a changed channel: {diff_body}"
    );
    assert!(out.exists(), "trace file written");
}

#[test]
fn override_without_log_is_usage_error() {
    // --override requires --log (clap `requires`): a usage error, exit 2.
    let cf = counterfactual_dir();
    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(cf.join("Project.m1prj"))
        .arg("--override")
        .arg("Root.CF.Sensor=5")
        .assert()
        .code(2);
}

#[test]
fn ok_run_writes_trace_with_output_channel() {
    let tmp = tempfile::tempdir().unwrap();
    let scenario = write_scenario(tmp.path(), SCENARIO);
    let out = tmp.path().join("trace.json");
    let mini = mini_dir();

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mini.join("Project.m1prj"))
        .arg("--config")
        .arg(mini.join("parameters.m1cfg"))
        .arg("--scenario")
        .arg(&scenario)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();

    let trace = std::fs::read_to_string(&out).expect("trace file written");
    // The output column appears with the computed value 50.
    assert!(
        trace.contains("Root.Demo.Output"),
        "trace missing output channel: {trace}"
    );
    assert!(
        trace.contains("50"),
        "trace missing computed value: {trace}"
    );
}

#[test]
fn csv_out_is_inferred_from_extension() {
    let tmp = tempfile::tempdir().unwrap();
    let scenario = write_scenario(tmp.path(), SCENARIO);
    let out = tmp.path().join("trace.csv");
    let mini = mini_dir();

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mini.join("Project.m1prj"))
        .arg("--config")
        .arg(mini.join("parameters.m1cfg"))
        .arg("--scenario")
        .arg(&scenario)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();

    let csv = std::fs::read_to_string(&out).expect("csv trace written");
    let first = csv.lines().next().unwrap_or_default();
    assert!(first.starts_with("time"), "csv header malformed: {first}");
    assert!(
        csv.contains("Root.Demo.Output"),
        "csv missing output channel: {csv}"
    );
}

#[test]
fn coverage_prints_report() {
    let mini = mini_dir();
    let assert = Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mini.join("Project.m1prj"))
        .arg("--config")
        .arg(mini.join("parameters.m1cfg"))
        .arg("--coverage")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    // The report labels every bucket deterministically.
    assert!(stdout.contains("Supported:"), "coverage stdout: {stdout}");
    assert!(stdout.contains("Assumed:"), "coverage stdout: {stdout}");
    assert!(stdout.contains("Stubbed:"), "coverage stdout: {stdout}");
    assert!(stdout.contains("Unsupported:"), "coverage stdout: {stdout}");
}

#[test]
fn missing_project_is_usage_error() {
    // No --project and no Project.m1prj discoverable from a temp cwd → exit 2.
    let tmp = tempfile::tempdir().unwrap();
    let scenario = write_scenario(tmp.path(), SCENARIO);

    Command::cargo_bin("m1-eval")
        .unwrap()
        .current_dir(tmp.path())
        .arg("--scenario")
        .arg(&scenario)
        .assert()
        .code(2);
}

#[test]
fn run_without_scenario_or_coverage_is_usage_error() {
    // A run needs either --scenario (to evaluate) or --coverage (static report).
    let mini = mini_dir();
    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mini.join("Project.m1prj"))
        .assert()
        .code(2);
}

#[test]
fn nonexistent_project_path_is_eval_error() {
    // A --project that points at a missing file: the engine tried to load and
    // failed → exit 1 (ran-but-reported), not a usage error.
    let tmp = tempfile::tempdir().unwrap();
    let scenario = write_scenario(tmp.path(), SCENARIO);

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(tmp.path().join("does-not-exist.m1prj"))
        .arg("--scenario")
        .arg(&scenario)
        .assert()
        .code(1);
}

#[test]
fn whole_project_flag_runs_every_scheduled_channel() {
    // Task 16: `--whole-project` overrides the scenario mode and drives the
    // multi-rate scheduler. The written trace header lists every scheduled
    // channel (the fast `Fast Out` and the slow `Slow Echo`), and the run exits 0.
    let tmp = tempfile::tempdir().unwrap();
    let scenario = write_scenario(tmp.path(), WHOLE_PROJECT_SCENARIO);
    let out = tmp.path().join("trace.csv");
    let mr = multirate_dir();

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mr.join("Project.m1prj"))
        .arg("--scenario")
        .arg(&scenario)
        .arg("--whole-project")
        .arg("--out")
        .arg(&out)
        .assert()
        .success();

    let csv = std::fs::read_to_string(&out).expect("csv trace written");
    let header = csv.lines().next().unwrap_or_default();
    assert!(
        header.contains("Root.MR.Fast Out"),
        "header missing fast channel: {header}"
    );
    assert!(
        header.contains("Root.MR.Slow Echo"),
        "header missing slow channel: {header}"
    );
    // The On-Startup function ran once before the periodic loop; its marker
    // channel appears and holds 1 on every tick.
    assert!(
        csv.contains("Root.MR.Started"),
        "startup channel must appear: {csv}"
    );
}

#[test]
fn whole_project_with_function_is_usage_error() {
    // `--whole-project` is mutually exclusive with `--function`: combining them is
    // a usage error (clap ArgGroup) → exit 2, before the engine even loads.
    let tmp = tempfile::tempdir().unwrap();
    let scenario = write_scenario(tmp.path(), WHOLE_PROJECT_SCENARIO);
    let mr = multirate_dir();

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mr.join("Project.m1prj"))
        .arg("--scenario")
        .arg(&scenario)
        .arg("--whole-project")
        .arg("--function")
        .arg("MR.Fast Reader")
        .assert()
        .code(2);
}

#[test]
fn whole_project_with_target_is_usage_error() {
    // `--whole-project` is mutually exclusive with `--target` too → exit 2.
    let tmp = tempfile::tempdir().unwrap();
    let scenario = write_scenario(tmp.path(), WHOLE_PROJECT_SCENARIO);
    let mr = multirate_dir();

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mr.join("Project.m1prj"))
        .arg("--scenario")
        .arg(&scenario)
        .arg("--whole-project")
        .arg("--target")
        .arg("Root.MR.Fast Out")
        .assert()
        .code(2);
}

#[test]
fn strict_inputs_reject_unknown_scenario_tables_and_misplaced_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let mut json = serde_json::json!({
        "mode": "function", "target": "Demo.Update", "duration_s": 0.03,
        "base_rate_hz": 100.0,
        "inputs": [{"channel": "Speed", "const": 20.0, "bias": 2.0}]
    });
    for (name, body, unknown) in [
        ("case.json", json.to_string(), "inputs.0.bias"),
        (
            "case.toml",
            format!("{SCENARIO}\n[[simulations.sensors]]\nchannel = 'Speed'\nbias = 10.0"),
            "simulations",
        ),
    ] {
        let path = tmp.path().join(name);
        std::fs::write(&path, body).unwrap();
        let mut cmd = Command::cargo_bin("m1-eval").unwrap();
        cmd.arg("--project")
            .arg(mini_dir().join("Project.m1prj"))
            .arg("--config")
            .arg(mini_dir().join("parameters.m1cfg"))
            .arg("--scenario")
            .arg(&path);
        cmd.assert().success();
        let failed = cmd.arg("--strict-inputs").assert().code(1);
        let stderr = String::from_utf8_lossy(&failed.get_output().stderr);
        assert!(stderr.contains(unknown), "{stderr}");
        assert!(failed.get_output().stdout.is_empty());
    }
    json["inputs"][0].as_object_mut().unwrap().remove("bias");
    let valid = json.to_string();
    assert!(m1_eval::ScenarioFile::from_json_strict(&valid).is_ok());
    assert!(m1_eval::ScenarioFile::from_json_strict(&format!("{valid} {{}}")).is_err());
}

#[test]
fn unresolved_target_is_eval_error() {
    // A scenario naming a function that does not exist in the project: the engine
    // ran and failed loud → exit 1.
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"
mode = "function"
target = "Nope.DoesNotExist"
duration_s = 0.01
base_rate_hz = 100.0
"#;
    let scenario = write_scenario(tmp.path(), body);
    let mini = mini_dir();

    Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(mini.join("Project.m1prj"))
        .arg("--config")
        .arg(mini.join("parameters.m1cfg"))
        .arg("--scenario")
        .arg(&scenario)
        .assert()
        .code(1);
}

#[test]
fn mixed_case_project_and_script_extensions_keep_the_declared_function_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("pRoJeCt.M1PRJ");
    std::fs::copy(mini_dir().join("Project.m1prj"), &project).unwrap();
    std::fs::copy(
        mini_dir().join("Scripts/Demo.Update.m1scr"),
        tmp.path().join("Demo.Update.M1SCR"),
    )
    .unwrap();
    let scenario = write_scenario(tmp.path(), SCENARIO);
    let run = || {
        let mut cmd = Command::cargo_bin("m1-eval").unwrap();
        cmd.env_remove("M1_PROJECT")
            .current_dir(tmp.path())
            .arg("--scenario")
            .arg(&scenario)
            .args([
                "--strict-inputs",
                "--debug-trace",
                "--set-input",
                "Gain=3.0",
            ]);
        cmd
    };
    let result = run().assert().success();
    let trace: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(trace["channels"]["Root.Demo.Output"][0], 60);
    assert_eq!(trace["debug"]["events"][0]["script"], "Demo.Update.m1scr");

    let sibling = tmp.path().join("Other");
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(sibling.join("demo.update.m1scr"), "Output = 0.0;").unwrap();
    let result = run().assert().code(1);
    assert!(
        String::from_utf8_lossy(&result.get_output().stderr).contains("duplicate script basename")
    );
}

#[test]
fn mixed_case_conventional_scripts_run_on_schedule_without_requiring_builtin_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let project = root.join("Project.m1prj");
    let scenario = write_scenario(
        root,
        &SCENARIO.replace(
            "mode = \"function\"\ntarget = \"Demo.Update\"",
            "mode = \"whole-project\"",
        ),
    );
    let xml = std::fs::read_to_string(mini_dir().join("Project.m1prj")).unwrap();
    let original = r#"<Component Classname="BuiltIn.FuncUser" Filename="Demo.Update.m1scr" Name="Root.Demo.Update"/>"#;
    let update = r#"
        <Component Classname="BuiltIn.GroupCompound" Name="Root.Events"/>
        <Component Classname="BuiltIn.EventKernel" Name="Root.Events.On 100Hz"/>
        <Component Classname="BuiltIn.MethodUser" Name="Root.Demo.Unused"/>
        <Component Classname="BuiltIn.FuncGenerated" Name="Root.Demo.Generated"/>
        <Component Classname="BuiltIn.FuncUser" Name="Root.Demo.Update">
            <Props SelectedTrigger="Root.Events.On 100Hz"/>
        </Component>"#;
    std::fs::write(root.join("DEMO.UPDATE.M1SCR"), "Output = Speed;").unwrap();
    let run = || {
        let mut cmd = Command::cargo_bin("m1-eval").unwrap();
        cmd.arg("--project")
            .arg(&project)
            .arg("--scenario")
            .arg(&scenario)
            .args(["--strict-inputs", "--debug-trace"]);
        cmd
    };
    for class in ["FuncUser", "CalFuncUser", "FuncGenerated", "MethodUser"] {
        std::fs::write(
            &project,
            xml.replace(original, &update.replace("FuncUser", class)),
        )
        .unwrap();
        let mut command = run();
        if class == "CalFuncUser" {
            // Calibration helpers are callable, never scheduled by a trigger.
            let scheduled = run().assert().success();
            let trace: serde_json::Value =
                serde_json::from_slice(&scheduled.get_output().stdout).unwrap();
            assert!(trace["channels"]["Root.Demo.Output"].is_null());
            command.args(["--function", "Root.Demo.Update"]);
        }
        let execution = command.assert().success();
        let trace: serde_json::Value =
            serde_json::from_slice(&execution.get_output().stdout).unwrap();
        assert_eq!(
            trace["channels"]["Root.Demo.Output"],
            serde_json::json!([20, 20, 20]),
            "{class}"
        );
        assert_eq!(trace["debug"]["events"][0]["script"], "Demo.Update.m1scr");
    }
    for ambiguous in [
        update.replace("Root.Demo.Unused", "Root.Demo.update"),
        update.replace(
            r#"Name="Root.Demo.Unused""#,
            r#"Name="Root.Demo.Unused" Filename="Demo.Update.m1scr""#,
        ),
    ] {
        std::fs::write(&project, xml.replace(original, &ambiguous)).unwrap();
        let execution = run().assert().code(1);
        assert!(
            String::from_utf8_lossy(&execution.get_output().stderr)
                .contains("ambiguous conventional")
        );
    }
}

#[test]
fn relative_script_declarations_keep_scope_and_basename_trace_keys() {
    let xml = std::fs::read_to_string(mini_dir().join("Project.m1prj")).unwrap();
    for (filename, folder, source) in [
        ("Scripts/Device.m1scr", "Scripts", "Device.m1scr"),
        (r"Scripts\Device.m1scr", "scripts", "dEVICE.M1SCR"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for directory in ["Backup", "Unused"] {
            std::fs::create_dir(root.join(directory)).unwrap();
            std::fs::write(root.join(directory).join("Device.m1scr"), "invalid backup").unwrap();
        }
        std::fs::create_dir(root.join(folder)).unwrap();
        std::fs::write(
            root.join("Project.m1prj"),
            xml.replace("Demo.Update.m1scr", filename),
        )
        .unwrap();
        std::fs::write(
            root.join(folder).join(source),
            "if (Speed > 0.0) { Output = Speed * Gain; }",
        )
        .unwrap();
        let scenario = write_scenario(root, SCENARIO);
        for target in ["Root.Demo.Update", "device", "DEVICE.M1SCR"] {
            let result = Command::cargo_bin("m1-eval")
                .unwrap()
                .current_dir(root)
                .args(["--project", "Project.m1prj", "--scenario"])
                .arg(&scenario)
                .args([
                    "--function",
                    target,
                    "--strict-inputs",
                    "--debug-trace",
                    "--set-input",
                    "Gain=3.0",
                    "--execution-coverage",
                    "coverage.json",
                ])
                .assert()
                .success();
            let trace: serde_json::Value =
                serde_json::from_slice(&result.get_output().stdout).unwrap();
            assert_eq!(trace["channels"]["Root.Demo.Output"][0], 60);
            let events = trace["debug"]["events"].as_array().unwrap();
            assert!(!events.is_empty());
            assert!(events.iter().all(|event| event["script"] == "Device.m1scr"));
            let report: serde_json::Value =
                serde_json::from_slice(&std::fs::read(root.join("coverage.json")).unwrap())
                    .unwrap();
            assert_eq!(report["scripts"].as_object().unwrap().len(), 1);
            assert_eq!(report["scripts"]["Device.m1scr"]["invocations"], 3);
            assert_eq!(
                report["scripts"]["Device.m1scr"]["decisions"][0]["true_count"],
                3
            );
            std::fs::remove_file(root.join("coverage.json")).unwrap();
        }
    }
}

#[test]
fn relative_declarations_require_a_unique_discovered_script_at_the_declared_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let project = root.join("Project.m1prj");
    let xml = std::fs::read_to_string(mini_dir().join("Project.m1prj")).unwrap();
    let scripts = root.join("Scripts");
    std::fs::create_dir(&scripts).unwrap();
    std::fs::write(scripts.join("Device.m1scr"), "Output = Speed;").unwrap();
    let check = |filename: &str, expected: &str| {
        std::fs::write(&project, xml.replace("Demo.Update.m1scr", filename)).unwrap();
        let error = m1_eval::Engine::load_strict(&project, None)
            .err()
            .expect("invalid declaration");
        assert!(
            error.to_string().contains(expected),
            "{filename:?}: {error}"
        );
    };
    for filename in [
        "/Scripts/Device.m1scr",
        r"\\host\Scripts\Device.m1scr",
        r"C:\Scripts\Device.m1scr",
        "C:Device.m1scr",
        "../Scripts/Device.m1scr",
        "Scripts/./Device.m1scr",
        "Scripts//Device.m1scr",
    ] {
        check(filename, "invalid project-relative");
    }
    check("Other/Device.m1scr", "does not match");
    check("Scripts/Missing.m1scr", "missing project-relative");
    let duplicate = xml.replace("Demo.Update.m1scr", "Scripts/Device.m1scr").replace(
        "</List>",
        r#"<Component Classname="BuiltIn.FuncUser" Filename="Other\DEVICE.M1SCR" Name="Root.Demo.Other"/></List>"#,
    );
    std::fs::write(&project, duplicate).unwrap();
    let error = m1_eval::Engine::load_strict(&project, None)
        .err()
        .expect("ambiguous declaration");
    assert!(
        error
            .to_string()
            .contains("ambiguous project script declarations")
    );
    std::fs::write(scripts.join("pRoJeCt.M1PRJ"), &xml).unwrap();
    check("Scripts/Device.m1scr", "missing project-relative");
    std::fs::write(root.join("Device.m1scr"), "Output = 42.0;").unwrap();
    check("Scripts/Device.m1scr", "does not match");
}

#[cfg(unix)]
#[test]
fn strict_cli_rejects_linked_sources_before_execution_but_default_loads_them() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("Project.m1prj");
    std::fs::copy(mini_dir().join("Project.m1prj"), &project).unwrap();
    std::os::unix::fs::symlink(mini_dir().join("Scripts"), tmp.path().join("Scripts")).unwrap();
    let scenario = write_scenario(tmp.path(), SCENARIO);
    let run = || {
        let mut cmd = Command::cargo_bin("m1-eval").unwrap();
        cmd.arg("--project")
            .arg(&project)
            .arg("--scenario")
            .arg(&scenario);
        cmd
    };
    run().assert().success();
    let result = run().arg("--strict-inputs").assert().code(1);
    assert!(String::from_utf8_lossy(&result.get_output().stderr).contains("symlink"));
}

#[test]
fn capabilities_are_discoverable_without_project_or_file_access() {
    let tmp = tempfile::tempdir().unwrap();
    let cmd = || {
        let mut cmd = Command::cargo_bin("m1-eval").unwrap();
        cmd.current_dir(tmp.path())
            .env("M1_PROJECT", tmp.path().join("missing.m1prj"));
        cmd
    };
    let help = cmd().arg("--help").assert().success();
    assert!(String::from_utf8_lossy(&help.get_output().stdout).contains("--capabilities"));
    let output = cmd().arg("--capabilities").assert().success().stderr("");
    let report: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(report["version"], 1);
    assert_eq!(report["package_version"], env!("CARGO_PKG_VERSION"));
    let features = report["features"].as_array().unwrap();
    for contract in [
        "strict_inputs",
        "aligned_trace",
        "simulation.buses",
        "simulation.sensors",
        "simulation.actuators",
        "simulation.serial_devices",
        "can_buffers",
        "execution_coverage",
        "debug_trace",
    ] {
        assert!(features.iter().any(|f| f == contract), "{contract}");
    }
    for args in [
        &["--project", "Project.m1prj"][..],
        &["--out", "trace.json"],
        &["--scenario", "scenario.toml"],
        &["--coverage"],
        &["--conformance", "fixture.toml"],
        &["--debug-trace"],
        &["extract"],
    ] {
        cmd().arg("--capabilities").args(args).assert().code(2);
    }
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}
