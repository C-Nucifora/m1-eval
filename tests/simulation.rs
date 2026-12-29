// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic closed-loop feedback, measurement error and virtual devices.

use m1_eval::{
    Engine, EvalError, InputSeries, RunOptions, ScenarioFile, Sensor, SerialDirection, SerialRx,
    Trace, Value,
};
use serde_json::{Value as Json, json};
use std::path::Path;

fn file() -> ScenarioFile {
    ScenarioFile::from_toml_str(include_str!("fixtures/controls-bench/scenario.toml")).unwrap()
}

fn engine() -> Engine {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/controls-bench");
    Engine::load_strict(&root.join("Project.m1prj"), None).unwrap()
}

fn run(file: &ScenarioFile) -> Result<Trace, EvalError> {
    let mut engine = engine();
    engine.set_run_options(RunOptions {
        strict_inputs: true,
        simulation: file.simulation.clone(),
        ..Default::default()
    });
    engine.run(&file.scenario)
}

#[test]
fn measurement_noise_is_seeded_and_never_feeds_back_into_the_actuator_state() {
    let file = file();
    let mut engine = engine();
    engine.set_run_options(RunOptions {
        simulation: file.simulation.clone(),
        ..Default::default()
    });
    let trace = engine.run(&file.scenario).unwrap();
    let repeated = engine
        .run_with_execution_coverage(&file.scenario)
        .unwrap()
        .0;
    assert_eq!(trace.to_aligned_json(), repeated.to_aligned_json());
    assert_eq!(
        trace.channels["Root.Bench.Position"],
        trace.channels["Root.Bench.Observed"]
    );
    assert_eq!(
        trace.channels["Root.Bench.Initial Position"][0],
        trace.channels["Root.Bench.Observed"][0]
    );
    let nominal: Vec<_> = trace
        .signal_samples
        .iter()
        .filter(|s| s.kind == "actuator")
        .map(|s| s.value)
        .collect();
    assert_eq!(nominal, [0.0, 5.0, 7.5, 8.75]);
    let (samples, remainder) = trace.signal_samples.as_chunks::<2>();
    assert!(remainder.is_empty());
    for (tick, pair) in samples.iter().enumerate() {
        assert_eq!(pair[0].input, if tick == 0 { None } else { Some(10.0) });
        assert_eq!(pair[1].input, Some(nominal[tick] as f64));
        let error = pair[1].value - nominal[tick] + 0.02 - tick as f32 * 0.001;
        assert!(error.abs() <= 0.2);
    }
    let mut changed = file.clone();
    changed.simulation.sensors[0].seed += 1;
    let changed = run(&changed).unwrap();
    assert_ne!(
        changed.channels["Root.Bench.Observed"],
        trace.channels["Root.Bench.Observed"]
    );
    assert_eq!(
        changed.channels["Root.Bench.Command"],
        trace.channels["Root.Bench.Command"]
    );
}

#[test]
fn bias_and_drift_apply_to_fresh_inputs_then_explicit_faults_take_precedence() {
    let mut file = file();
    file.simulation.sensors = vec![Sensor {
        channel: "Demand".into(),
        bias: 1.0,
        drift_per_s: 100.0,
        ..Default::default()
    }];
    file.simulation.actuators[0].gain = 2.0;
    file.simulation.actuators[0].offset = -1.0;
    file.simulation.actuators[0].time_constant_s = 0.0;
    let trace = run(&file).unwrap();
    let aligned: Json = serde_json::from_str(&trace.to_aligned_json()).unwrap();
    assert_eq!(
        aligned["channels"]["Root.Bench.Command"],
        json!([11, 12, 13, 14])
    );
    assert_eq!(
        aligned["channels"]["Root.Bench.Observed"],
        json!([0, 21, 23, 25])
    );
    assert_eq!(
        aligned["channel_sources"]["Root.Bench.Position"],
        json!(["external", "external", "external", "external"])
    );
    file.scenario
        .overrides
        .push(InputSeries::from_assignment("Demand=0.0").unwrap());
    let overridden = run(&file).unwrap();
    assert_eq!(
        overridden.channels["Root.Bench.Command"],
        vec![Value::m1_float(0.0); 4]
    );
    assert_eq!(overridden.signal_samples[1].value, 11.0);
}

#[test]
fn delayed_serial_replies_use_the_existing_rx_order_and_model_only_matching_requests() {
    let mut file = file();
    file.scenario.serial.rx = vec![
        SerialRx {
            port: 0,
            time_s: 0.01,
            bytes: vec![7],
        },
        SerialRx {
            port: 0,
            time_s: 0.025,
            bytes: vec![9],
        },
    ];
    let trace = run(&file).unwrap();
    let received: Vec<_> = trace
        .serial
        .iter()
        .filter(|e| e.direction == SerialDirection::Rx)
        .map(|e| (e.time.base_tick, e.bytes.clone()))
        .collect();
    assert_eq!(
        received,
        [(1, vec![7, 90]), (2, vec![90]), (3, vec![9, 90])]
    );
    file.simulation.serial_devices[0].delay_s = 0.0;
    let trace = run(&file).unwrap();
    assert_eq!(
        trace.channels["Root.Bench.Device Byte"][0],
        Value::m1_integer(90)
    );
    file.simulation.serial_devices[0].request = vec![0];
    file.scenario.serial.rx.clear();
    let trace = run(&file).unwrap();
    assert_eq!(trace.serial.len(), 4);
    assert_eq!(
        trace.channels["Root.Bench.Device Byte"],
        vec![Value::m1_integer(-1); 4]
    );
}

#[test]
fn serial_responses_keep_their_position_relative_to_grid_boundaries() {
    let mut file = file();
    file.scenario.duration_s = 0.3;
    for (delay_s, first_tick) in [
        (0.01_f64.next_down(), 1),
        (0.01, 1),
        (0.01_f64.next_up(), 2),
    ] {
        file.simulation.serial_devices[0].delay_s = delay_s;
        let trace = run(&file).unwrap();
        let received: Vec<_> = trace
            .serial
            .iter()
            .filter(|e| e.direction == SerialDirection::Rx)
            .map(|e| (e.time.base_tick, e.bytes.clone()))
            .collect();
        let expected: Vec<_> = (first_tick..30).map(|tick| (tick, vec![90])).collect();
        assert_eq!(received, expected, "delay_s = {delay_s}");
    }
}

#[test]
fn simulation_targets_always_resolve_and_reject_invalid_models() {
    let invalid = |edit: fn(&mut ScenarioFile)| {
        let mut file = file();
        edit(&mut file);
        let mut engine = engine();
        engine.set_run_options(RunOptions {
            simulation: file.simulation,
            ..Default::default()
        });
        assert!(engine.run(&file.scenario).is_err());
    };
    invalid(|f| f.simulation.sensors[0].channel = "Posiiton".into());
    invalid(|f| f.simulation.sensors[0].channel = "Root.Bench.Observed".into());
    invalid(|f| f.simulation.sensors[0].noise_amplitude = -0.5);
    invalid(|f| f.simulation.sensors[0].bias = f64::NAN);
    invalid(|f| f.simulation.sensors.push(f.simulation.sensors[0].clone()));
    invalid(|f| f.simulation.actuators[0].time_constant_s = -1.0);
    invalid(|f| f.simulation.actuators[0].command = "Comand".into());
    invalid(|f| f.simulation.actuators[0].feedback = "Device Byte".into());
    invalid(|f| f.simulation.actuators[0].initial = f64::MAX);
    invalid(|f| {
        f.simulation
            .actuators
            .push(f.simulation.actuators[0].clone())
    });
    invalid(|f| {
        f.scenario
            .inputs
            .push(InputSeries::from_assignment("Position=12.0").unwrap())
    });
    invalid(|f| f.simulation.serial_devices[0].port = -1);
    invalid(|f| f.simulation.serial_devices[0].response.clear());
    invalid(|f| f.simulation.serial_devices[0].delay_s = f64::NAN);
    invalid(|f| f.simulation.serial_devices[0].request = vec![0; 257]);
    invalid(|f| {
        f.simulation
            .serial_devices
            .push(f.simulation.serial_devices[0].clone())
    });
}

#[test]
fn json_and_toml_settings_have_the_same_runtime_contract() {
    let json = json!({
        "mode":"whole-project","base_rate_hz":100.0,"duration_s":0.04,
        "inputs":[{"channel":"Root.Bench.Demand","const":10.0}],
        "simulation":{
            "actuators":[{"command":"Root.Bench.Command","feedback":"Root.Bench.Position","time_constant_s":0.01}],
            "sensors":[{"channel":"Root.Bench.Position","noise_amplitude":0.2,"seed":7,"bias":-0.02,"drift_per_s":0.1}],
            "serial_devices":[{"port":0,"request":[49],"response":[90],"delay_s":0.01}]
        }
    });
    let from_json = ScenarioFile::from_json_str(&json.to_string()).unwrap();
    assert_eq!(
        run(&from_json).unwrap().to_aligned_json(),
        run(&file()).unwrap().to_aligned_json()
    );
}
