// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end source navigation and execution-history regression cases.

use assert_cmd::Command;
use m1_eval::{DebugEvent, Engine, RunOptions, Scenario, Trace};
use serde_json::{Value as Json, json};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn run(project: &Path, scenario: &str) -> Trace {
    let mut engine = Engine::load(&project.join("Project.m1prj"), None).unwrap();
    let scenario = Scenario::from_toml_str(scenario).unwrap();
    let legacy = engine.run(&scenario).unwrap();
    assert!(legacy.debug_events().is_none());
    engine.set_run_options(RunOptions {
        debug_trace: true,
        strict_inputs: true,
        ..Default::default()
    });
    let trace = engine.run(&scenario).unwrap();
    assert_eq!(trace.to_json(), legacy.to_json());
    let (with_coverage, _) = engine.run_with_execution_coverage(&scenario).unwrap();
    assert_eq!(with_coverage.to_aligned_json(), trace.to_aligned_json());
    for (id, event) in trace.debug_events().unwrap().iter().enumerate() {
        assert!(event.inputs.iter().all(|&input| input < id));
        let path = project.join("Scripts").join(&event.script);
        let path = if path.exists() {
            path
        } else {
            project.join(&event.script)
        };
        let script = m1_workspace::read_text(&path).unwrap();
        assert!(!script[event.offset..event.end].is_empty());
    }
    trace
}

fn mini(source: impl AsRef<[u8]>) -> Trace {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixture("mini").join("Project.m1prj"),
        dir.path().join("Project.m1prj"),
    )
    .unwrap();
    std::fs::write(dir.path().join("Demo.Update.m1scr"), source).unwrap();
    run(
        dir.path(),
        r#"
mode="function"
target="Demo.Update"
duration_s=0.03
base_rate_hz=100.0
[[inputs]]
channel="Speed"
series=[[0,1.0],[0.01,2.0],[0.02,-1.0]]
"#,
    )
}

fn event(events: &[DebugEvent], tick: u64, kind: &str, name: &str) -> usize {
    events
        .iter()
        .position(|e| e.tick == tick && e.kind == kind && e.name == name)
        .unwrap_or_else(|| panic!("missing tick {tick} {kind} {name}"))
}

#[test]
fn event_offsets_match_editor_text_for_windows_1252_and_utf8_bom_scripts() {
    let text = "// coolant °C\nOutput = Speed * Gain;\n";
    for source in [
        b"// coolant \xb0C\nOutput = Speed * Gain;\n".to_vec(),
        format!("\u{feff}{text}").into_bytes(),
    ] {
        let trace = mini(source);
        let events = trace.debug_events().unwrap();
        for (kind, name, expected) in [
            ("read", "Root.Demo.Speed", "Speed"),
            ("read", "Root.Demo.Gain", "Gain"),
            ("write", "Root.Demo.Output", "Output"),
        ] {
            let e = &events[event(events, 0, kind, name)];
            assert_eq!(&text[e.offset..e.end], expected);
        }
    }
}

#[test]
fn controls_statics_and_locals_point_to_actual_executions() {
    let script = r#"// µ is a multibyte prefix
static local total = 0.0;
if (Speed > 0.0 and Speed < 3.0)
{
    local gain = Speed > 1.0 ? 3.0 : 2.0;
    total += Speed * gain;
    Output = total;
}
else
{
    Output = 0.0;
}"#;
    let trace = mini(script);
    let events = trace.debug_events().unwrap();
    let update = event(events, 1, "state", "total");
    assert_eq!(events[update].value, 8);
    assert!(
        events[update]
            .inputs
            .iter()
            .any(|&id| events[id].tick == 0 && events[id].name == "total" && events[id].value == 2)
    );
    let out = event(events, 1, "write", "Root.Demo.Output");
    assert_eq!(&script[events[out].offset..events[out].end], "Output");
    assert!(
        events[out]
            .inputs
            .contains(&event(events, 1, "decision", "if"))
    );
    let read = event(events, 1, "read", "total");
    assert!(events[read].inputs.contains(&update));
    let gain = event(events, 1, "local", "gain");
    assert_eq!(events[gain].value, 3);
    assert!(
        events[event(events, 1, "read", "gain")]
            .inputs
            .contains(&gain)
    );
    assert_eq!(events[event(events, 2, "decision", "and")].value, false);
    assert_eq!(
        events
            .iter()
            .filter(|e| e.tick == 2 && e.name == "Root.Demo.Speed")
            .count(),
        1
    );
    assert!(!events.iter().any(|e| e.tick == 2 && e.kind == "local"));
    assert_eq!(
        events[event(events, 2, "write", "Root.Demo.Output")].value,
        0
    );
}

#[test]
fn a_seeded_input_never_inherits_a_prior_script_writer() {
    let trace = mini("Output = Speed;\nSpeed = 5.0;\n");
    let events = trace.debug_events().unwrap();
    for tick in 0..3 {
        let id = event(events, tick, "read", "Root.Demo.Speed");
        assert!(events[id].inputs.is_empty());
    }
}

#[test]
fn relative_declarations_preserve_scheduled_and_inline_trace_locations() {
    for (name, scenario, scripts) in [
        (
            "multirate",
            r#"mode="whole-project"
duration_s=0.04
base_rate_hz=100.0
[[inputs]]
channel="Root.MR.Seed"
const=2.0"#,
            ["MR.Init.m1scr", "MR.Slow Writer.m1scr"],
        ),
        (
            "userfn",
            r#"mode="function"
target="Caller.Update"
duration_s=0.02
base_rate_hz=100.0
[[inputs]]
channel="Input"
const=2.0"#,
            ["Caller.Update.m1scr", "Helper.Compute.m1scr"],
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let xml = std::fs::read_to_string(fixture(name).join("Project.m1prj")).unwrap();
        std::fs::write(
            tmp.path().join("Project.m1prj"),
            xml.replace("Filename=\"", "Filename=\"Scripts\\"),
        )
        .unwrap();
        let directory = tmp.path().join("Scripts");
        std::fs::create_dir(&directory).unwrap();
        for entry in std::fs::read_dir(fixture(name).join("Scripts")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), directory.join(entry.file_name())).unwrap();
        }
        let actual = run(tmp.path(), scenario);
        let expected = run(&fixture(name), scenario);
        assert_eq!(actual.to_aligned_json(), expected.to_aligned_json());
        let events = actual.debug_events().unwrap();
        for script in scripts {
            assert!(events.iter().any(|event| event.script == script));
        }
    }
}

#[test]
fn nested_calls_link_arguments_and_return_values_by_invocation() {
    let trace = run(
        &fixture("userfn"),
        r#"
mode="function"
target="Caller.Update"
duration_s=0.02
base_rate_hz=100.0
[[inputs]]
channel="Input"
const=2.0
"#,
    );
    let events = trace.debug_events().unwrap();
    for tick in 0..2 {
        let argument = event(events, tick, "read", "Root.Caller.Input");
        let read = event(events, tick, "read", "In.x");
        let out = event(events, tick, "local", "Out");
        let call = event(events, tick, "expression", "Helper.Compute");
        let write = event(events, tick, "write", "Root.Caller.Output");
        assert_eq!(events[read].script, "Helper.Compute.m1scr");
        assert_eq!(events[read].inputs, [argument]);
        assert!(events[call].inputs.contains(&out));
        assert_eq!(events[write].inputs, [call]);
        assert_eq!(events[write].value, 4);
    }
}

#[test]
fn startup_held_writers_and_operator_history_share_one_index_space() {
    let trace = run(
        &fixture("multirate"),
        r#"
mode="whole-project"
duration_s=0.04
base_rate_hz=100.0
[[inputs]]
channel="Root.MR.Seed"
const=2.0
"#,
    );
    let events = trace.debug_events().unwrap();
    let startup = event(events, 0, "write", "Root.MR.Started");
    assert_eq!(events[startup].phase, "startup");
    let held = event(events, 1, "read", "Root.MR.Slow Out");
    assert!(
        events[held]
            .inputs
            .contains(&event(events, 0, "write", "Root.MR.Slow Out"))
    );
    let first = event(events, 0, "state", "Integral.Normal.acc");
    let second = event(events, 2, "state", "Integral.Normal.acc");
    assert!(events[second].inputs.contains(&first));
    assert!(
        !events
            .iter()
            .any(|e| e.tick == 1 && e.name == "Integral.Normal.acc")
    );
    assert!(
        events[event(events, 2, "expression", "Integral.Normal")]
            .inputs
            .contains(&second)
    );
}

#[test]
fn cli_debug_replay_uses_aligned_stdout_with_no_synthetic_source_sites() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("input.csv");
    std::fs::write(&log, "time,Sensor,Mid,Result\n0,3,6,7\n0.02,3,6,7\n").unwrap();
    let cmd = || {
        let mut c = Command::cargo_bin("m1-eval").unwrap();
        c.arg("--project")
            .arg(fixture("counterfactual").join("Project.m1prj"))
            .arg("--log")
            .arg(&log)
            .args(["--override", "Root.CF.Sensor=5", "--debug-trace"]);
        c
    };
    let result = cmd().assert().success();
    let body: Json = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(body["trace_version"], 2);
    assert_eq!(body["debug"]["version"], 1);
    assert_eq!(body["channels"]["Root.CF.Result"], json!([11, 11]));
    let events = body["debug"]["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(
        events
            .iter()
            .all(|event| event["script"].as_str().unwrap().ends_with(".m1scr"))
    );
    for args in [
        vec!["--trace-format", "legacy"],
        vec!["--out", "unused.csv"],
        vec!["--coverage"],
    ] {
        cmd().args(args).assert().code(2);
    }
}

#[test]
fn debugger_output_protects_project_values_and_refuses_existing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let scenario = tmp.path().join("scenario.json");
    let body = r#"{"mode":"function","target":"Demo.Update","base_rate_hz":100.0,"duration_s":0.01,"inputs":[{"channel":"Speed","const":5.0}]}"#;
    std::fs::write(&scenario, body).unwrap();
    let run = |path: &Path| {
        let mut c = Command::cargo_bin("m1-eval").unwrap();
        c.arg("--project")
            .arg(fixture("mini").join("Project.m1prj"))
            .arg("--scenario")
            .arg(&scenario)
            .arg("--debug-trace")
            .arg("--out")
            .arg(path);
        c
    };
    run(&scenario).assert().code(1);
    assert_eq!(std::fs::read_to_string(&scenario).unwrap(), body);
    let trace = tmp.path().join("trace.json");
    run(&trace).assert().success();
    run(&trace).assert().code(1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&trace).unwrap().permissions().mode() & 0o077,
            0
        );
    }
}
