// SPDX-License-Identifier: GPL-3.0-or-later
//! Input resolution and exact-tick interchange contracts for CLI consumers.

use assert_cmd::Command;
use m1_eval::{InputSeries, Trace, Value};
use serde_json::{Value as Json, json};
use std::path::Path;

const MINI: &str = r#"
mode = "function"
target = "Demo.Update"
duration_s = 0.03
base_rate_hz = 100.0
[[inputs]]
channel = "Speed"
const = 2.0
"#;

fn project(fixture: &str) -> Command {
    let mut cmd = Command::cargo_bin("m1-eval").unwrap();
    cmd.arg("--project").arg(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/{fixture}/Project.m1prj")),
    );
    cmd
}

fn scenario(dir: &Path, fixture: &str, body: &str) -> Command {
    let path = dir.join("scenario.toml");
    std::fs::write(&path, body).unwrap();
    let mut cmd = project(fixture);
    cmd.arg("--scenario").arg(&path);
    cmd
}

fn output(cmd: &mut Command) -> Json {
    serde_json::from_slice(&cmd.assert().success().get_output().stdout).unwrap()
}

#[test]
fn strict_mode_rejects_a_typo_in_each_layer_before_writing_results() {
    let tmp = tempfile::tempdir().unwrap();
    for (layer, field) in [
        ("inputs", "const"),
        ("overrides", "const"),
        ("initial_state", "value"),
    ] {
        let body = format!("{MINI}\n[[{layer}]]\nchannel='Gian'\n{field}=5.0");
        let path = tmp.path().join("trace.json");
        let result = scenario(tmp.path(), "mini", &body)
            .arg("--strict-inputs")
            .arg("--out")
            .arg(&path)
            .assert()
            .code(1);
        assert!(String::from_utf8_lossy(&result.get_output().stderr).contains("Gian"));
        assert!(!path.exists());
    }
}

#[test]
fn strict_mode_accepts_relative_names_value_compounds_and_independent_io() {
    let tmp = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{MINI}
[[inputs]]
channel = "Sensor Compound"
const = 3.0
[[inputs]]
channel = "Parent.Sibling"
const = 1.0
[[io]]
call = "System.FlashSize"
const = 1024
[[initial_state]]
channel = "Output"
value = 0.0
[[overrides]]
channel = "Root.Demo.Speed"
const = 4.0
"#
    );
    let result = output(scenario(tmp.path(), "mini", &body).args([
        "--strict-inputs",
        "--trace-format",
        "aligned",
        "--set-input",
        r#"Speed={"series":[[0,1.0],[0.01,5.0]]}"#,
        "--set-input",
        "Gain=3.0",
    ]));
    assert_eq!(result["trace_version"], 2);
    assert_eq!(result["channels"]["Root.Demo.Output"], json!([3, 15, 15]));
    assert_eq!(
        result["channel_sources"]["Root.Demo.Output"],
        json!(["computed", "computed", "computed"])
    );
    assert_eq!(
        result["channel_sources"]["Root.Demo.Speed"],
        json!(["external", "external", "external"])
    );
    let diagnostics = &result["input_diagnostics"];
    assert_eq!(diagnostics["unknown"], json!([]));
    assert_eq!(
        diagnostics["resolved"],
        json!([
            "Root.Demo.Gain",
            "Root.Demo.Output",
            "Root.Demo.Sensor Compound",
            "Root.Demo.Speed",
            "Root.Sibling"
        ])
    );
    assert_eq!(
        diagnostics["bindings"][0],
        json!({"kind":"input","name":"Speed","path":"Root.Demo.Speed"})
    );
    assert_eq!(diagnostics["bindings"][6]["kind"], "set_input");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("scenario.toml")).unwrap(),
        body
    );
}

#[test]
fn alias_collisions_and_non_value_targets_are_errors() {
    let tmp = tempfile::tempdir().unwrap();
    for name in ["Root.Demo.Speed", "Root.Demo.Update", "Root.Demo"] {
        let body = format!("{MINI}\n[[inputs]]\nchannel='{name}'\nconst=3.0");
        scenario(tmp.path(), "mini", &body)
            .arg("--strict-inputs")
            .assert()
            .code(1);
    }
    for specs in [
        vec!["--set-input", "Gian=1"],
        vec!["--set-input", "Speed=1", "--set-input", "Root.Demo.Speed=2"],
    ] {
        scenario(tmp.path(), "mini", MINI)
            .args(specs)
            .assert()
            .code(1);
    }
    for spec in [
        "Speed=",
        "=5",
        "Speed=null",
        "Speed=inf",
        "Speed={\"series\":[]}",
        r#"Speed={"series":[[1,1],[0,0]]}"#,
    ] {
        scenario(tmp.path(), "mini", MINI)
            .args(["--set-input", spec])
            .assert()
            .code(2);
    }
    let typed = InputSeries::from_assignment(r#"Counter={"unsigned":4294967295}"#).unwrap();
    assert_eq!(typed.sample(1.0), Value::m1_unsigned(u32::MAX));
}

#[test]
fn default_json_keeps_legacy_shape_and_alignment_is_opt_in() {
    let tmp = tempfile::tempdir().unwrap();
    let body = format!("{MINI}\n[[inputs]]\nchannel='Gian'\nconst=5.0");
    let legacy = output(&mut scenario(tmp.path(), "mini", &body));
    let aligned = output(scenario(tmp.path(), "mini", &body).args(["--trace-format", "aligned"]));
    for key in ["trace_version", "channel_sources", "input_diagnostics"] {
        assert!(legacy.get(key).is_none());
    }
    assert_eq!(legacy["channels"], aligned["channels"]);
    assert_eq!(aligned["input_diagnostics"]["unknown"], json!(["Gian"]));
    assert_eq!(
        aligned["input_diagnostics"]["defaulted"],
        json!(["Root.Demo.Gain"])
    );
    assert_eq!(
        aligned["input_diagnostics"]["bindings"][1]["path"],
        Json::Null
    );
}

#[test]
fn exact_csv_and_json_keep_late_first_assignment_gaps_and_last_write() {
    let mut trace = Trace::new();
    trace.push_tick(0.0);
    trace.push_tick(0.1);
    trace.record_channel("late", Value::m1_integer(3));
    trace.record_channel("late", Value::m1_integer(4));
    trace.push_tick(0.2);
    trace.push_tick(0.3);
    trace.record_channel("late", Value::m1_integer(7));
    let aligned: Json = serde_json::from_str(&trace.to_aligned_json()).unwrap();
    let legacy: Json = serde_json::from_str(&trace.to_json()).unwrap();
    assert_eq!(aligned["channels"]["late"], json!([null, 4, null, 7]));
    assert_eq!(
        aligned["channel_sources"]["late"],
        json!([null, "computed", null, "computed"])
    );
    assert_eq!(legacy["channels"]["late"], json!([4, 7]));
    assert_eq!(trace.to_csv(), "time,late\n0,\n0.1,4\n0.2,\n0.3,7\n");
}

#[test]
fn multirate_and_initial_holds_preserve_per_tick_provenance() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"
mode="whole-project"
duration_s=0.04
base_rate_hz=100.0
[[initial_state]]
channel="Root.MR.Seed"
value=2.0
"#;
    let result = output(scenario(tmp.path(), "multirate", body).args([
        "--strict-inputs",
        "--trace-format",
        "aligned",
    ]));
    assert_eq!(
        result["channel_sources"]["Root.MR.Slow Out"],
        json!(["computed", "held", "computed", "held"])
    );
    assert_eq!(
        result["channel_sources"]["Root.MR.Seed"],
        json!([
            "external",
            "held_external",
            "held_external",
            "held_external"
        ])
    );
}

#[test]
fn replay_validates_deliberate_overrides_and_keeps_unrelated_log_columns() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("input.csv");
    std::fs::write(
        &log,
        "time,Sensor,Mid,Result,Extra\n0,1,2,3,7\n0.02,1,2,3,7\n",
    )
    .unwrap();
    let replay = || {
        let mut cmd = project("counterfactual");
        cmd.arg("--log")
            .arg(&log)
            .args(["--strict-inputs", "--trace-format", "aligned"]);
        cmd
    };
    let result = output(replay().args(["--override", "Root.CF.Sensor=4"]));
    assert_eq!(result["input_diagnostics"]["unknown"], json!(["Extra"]));
    assert_eq!(result["channels"]["Extra"][0], 7);
    replay()
        .args([
            "--override",
            "Root.CF.Sensor=4",
            "--override",
            "Root.CF.Snesor=3",
        ])
        .assert()
        .code(1);
}

#[test]
fn programmatic_replacements_need_the_same_timeline_as_wire_inputs() {
    use m1_eval::{Engine, InputKind, RunOptions, Scenario};
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini/Project.m1prj");
    let mut engine = Engine::load(&project, None).unwrap();
    let scenario = Scenario::from_toml_str(MINI).unwrap();
    let value = Value::m1_float(1.0);
    for points in [
        vec![],
        vec![(f64::NAN, value.clone())],
        vec![(1.0, value.clone()), (1.0, value.clone())],
    ] {
        engine.set_run_options(RunOptions {
            set_inputs: vec![InputSeries {
                channel: "Speed".into(),
                kind: InputKind::Series(points),
            }],
            ..Default::default()
        });
        assert!(engine.run(&scenario).is_err());
    }
}
