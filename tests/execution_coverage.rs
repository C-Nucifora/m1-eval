// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression scenarios for decision counts and source locations.

use assert_cmd::Command;
use m1_eval::{DecisionKind, Engine, Scenario};
use std::fs;
use std::path::Path;

fn project(fixture: &str, scripts: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    fs::copy(
        base.join(fixture).join("Project.m1prj"),
        tmp.path().join("Project.m1prj"),
    )
    .unwrap();
    for (name, body) in scripts {
        fs::write(tmp.path().join(name), body).unwrap();
    }
    tmp
}

#[test]
fn count_only_evaluated_paths_and_keep_unused_source_in_the_denominator() {
    use DecisionKind::*;
    let source = r#"if (Speed < 0.0 or Speed > 1.0)
{
    Output = Speed;
}
else if (Speed > 0.0)
{
    Output = Speed > 0.0 and Speed < 1.5 and Speed < 2.0 ? 1.0 : -1.0;
}
when (Speed > 0.0)
{
    is (true) { Output = 1.0; }
    is (false) { Output = 2.0; }
    is (true) { Output = -1.0; }
}
"#;
    let tmp = project(
        "mini",
        &[
            ("Demo.Update.m1scr", source),
            ("Unused Script.m1scr", "if (true) { Output = 3.0; }"),
        ],
    );
    let engine = Engine::load(&tmp.path().join("Project.m1prj"), None).unwrap();
    let scenario = Scenario::from_toml_str(
        r#"mode = "function"
target = "Demo.Update"
duration_s = 0.04
base_rate_hz = 100.0
[[inputs]]
channel = "Root.Demo.Speed"
series = [[0.00, -1.0], [0.01, 0.0], [0.02, 1.0], [0.03, 2.0]]
"#,
    )
    .unwrap();
    let (trace, coverage) = engine.run_with_execution_coverage(&scenario).unwrap();
    assert_eq!(trace.to_json(), engine.run(&scenario).unwrap().to_json());
    let (_, repeat) = engine.run_with_execution_coverage(&scenario).unwrap();
    assert_eq!(coverage, repeat);
    assert_eq!(
        (coverage.covered_outcomes, coverage.total_outcomes),
        (12, 20)
    );
    let active = &coverage.scripts["Demo.Update.m1scr"];
    assert_eq!(active.invocations, 4);
    assert_eq!(
        active
            .decisions
            .iter()
            .map(|d| (d.kind, d.true_count, d.false_count))
            .collect::<Vec<_>>(),
        [
            (If, 2, 2),
            (Or, 1, 3),
            (If, 1, 1),
            (And, 1, 0),
            (And, 1, 0),
            (Ternary, 1, 0),
            (Is, 2, 2),
            (Is, 2, 0),
            (Is, 0, 0),
        ]
    );
    let unused = &coverage.scripts["Unused Script.m1scr"];
    assert_eq!(unused.invocations, 0);
    assert_eq!(unused.decisions[0].true_count, 0);
    assert_eq!(unused.decisions[0].false_count, 0);
}

#[test]
fn expansion_preserves_original_offsets_and_callee_locations() {
    let source = r#"expand (i = 9 to 10) {
    local A$(i) = i;
    expand (j = 2 to 1) {
        local B$(i)X$(j) = A$(i);
        Output = Helper.Compute(Input);
        if (B$(i)X$(j) eq 9) { Output = 3.0; }
    }
}
"#;
    let tmp = project(
        "userfn",
        &[
            ("Caller.Update.m1scr", source),
            ("Helper.Compute.m1scr", "Out = In.x > 0.0 ? 1.0 : -1.0;"),
        ],
    );
    let engine = Engine::load(&tmp.path().join("Project.m1prj"), None).unwrap();
    let scenario = Scenario::from_toml_str(
        r#"mode = "function"
target = "Caller.Update"
duration_s = 0.01
base_rate_hz = 100.0
[[inputs]]
channel = "Root.Caller.Input"
const = 1.0
"#,
    )
    .unwrap();
    let (trace, coverage) = engine.run_with_execution_coverage(&scenario).unwrap();
    let call = (
        "Caller.Update.m1scr".to_string(),
        source.find("Helper.Compute").unwrap(),
    );
    for run in [trace, engine.run(&scenario).unwrap()] {
        assert_eq!(run.expr_values_at_tick(&call, 0).len(), 4);
        assert!(run.expr_values_at_tick(&call, 1).is_empty());
    }
    let site = &coverage.scripts["Caller.Update.m1scr"].decisions[0];
    assert_eq!(site.byte_offset, source.find("if (").unwrap());
    assert_eq!((site.line, site.column), (6, 9));
    assert_eq!((site.true_count, site.false_count), (2, 2));
    let helper = &coverage.scripts["Helper.Compute.m1scr"];
    assert_eq!(helper.invocations, 4);
    assert_eq!(helper.decisions[0].true_count, 4);
}

#[test]
fn replay_reports_only_recomputed_scripts_and_refuses_to_replace_a_report() {
    let tmp = project(
        "counterfactual",
        &[
            ("Z.A.m1scr", "Mid = Sensor > 2.0 ? Sensor : 0.0;"),
            ("B.B.m1scr", "Result = Mid + 1.0;"),
            ("C.C.m1scr", "if (true) { Other = 42.0; }"),
        ],
    );
    fs::write(
        tmp.path().join("log.csv"),
        "time,Sensor,Mid,Result,Other\n0,3,6,7,42\n0.1,3,6,7,42\n",
    )
    .unwrap();
    let run = || {
        let mut cmd = Command::cargo_bin("m1-eval").unwrap();
        cmd.current_dir(tmp.path())
            .args(["--project", "Project.m1prj", "--log", "log.csv"]);
        cmd
    };
    run()
        .args(["--execution-coverage", "plain.json"])
        .assert()
        .success();
    let read = |name| -> serde_json::Value {
        serde_json::from_slice(&fs::read(tmp.path().join(name)).unwrap()).unwrap()
    };
    assert_eq!(read("plain.json")["covered_outcomes"], 0);
    run()
        .args([
            "--override",
            "Root.CF.Sensor=true ? 4.0 : -1.0",
            "--execution-coverage",
            "counted.json",
        ])
        .assert()
        .success();
    let counted = read("counted.json");
    assert_eq!(counted["schema_version"], 1);
    assert_eq!(counted["total_outcomes"], 4);
    assert_eq!(counted["covered_outcomes"], 1);
    assert_eq!(
        counted["scripts"]["Z.A.m1scr"]["decisions"][0]["true_count"],
        10
    );
    assert_eq!(counted["scripts"]["C.C.m1scr"]["invocations"], 0);
    run()
        .args(["--execution-coverage", "counted.json"])
        .assert()
        .code(1);
    assert_eq!(read("counted.json"), counted);
    run()
        .args(["--execution-coverage", "a.json", "--out", "a.json"])
        .assert()
        .code(2);
    fs::create_dir(tmp.path().join("folder")).unwrap();
    run()
        .args([
            "--execution-coverage",
            "a.json",
            "--diff",
            "folder/../a.json",
        ])
        .assert()
        .code(2);
    assert!(!tmp.path().join("a.json").exists());
}
