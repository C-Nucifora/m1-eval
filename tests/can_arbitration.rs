// SPDX-License-Identifier: GPL-3.0-or-later
//! Timing, priority and queue pressure on synthetic classic CAN buses.

use assert_cmd::Command;
use m1_eval::{
    CanBus, CanRx, CanTransferDirection, Engine, RunOptions, Scenario, ScenarioFile, Trace, Value,
};
use serde_json::{Value as Json, json};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/can-bench")
        .join(name)
}

fn file() -> ScenarioFile {
    ScenarioFile::from_toml_str(include_str!("fixtures/can-bench/scenario.toml")).unwrap()
}

fn run(file: &ScenarioFile) -> Result<Trace, m1_eval::EvalError> {
    let mut engine = Engine::load_strict(&fixture("Project.m1prj"), None)?;
    engine.set_run_options(RunOptions {
        strict_inputs: true,
        simulation: file.simulation.clone(),
        ..Default::default()
    });
    engine.run(&file.scenario)
}

fn rx(bus: i32, id: u32, extended: bool, time_s: f64) -> CanRx {
    CanRx {
        bus,
        id,
        extended,
        time_s,
        bytes: vec![0; 8],
    }
}

#[test]
fn cli_delivers_frames_after_wire_time_and_keeps_intent_events_separate() {
    let result = Command::cargo_bin("m1-eval")
        .unwrap()
        .arg("--project")
        .arg(fixture("Project.m1prj"))
        .arg("--scenario")
        .arg(fixture("scenario.toml"))
        .args(["--strict-inputs", "--trace-format", "aligned"])
        .assert()
        .success();
    let trace: Json = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(
        trace["channels"]["Root.Bench.Received"],
        json!([0, 291, 752, 0])
    );
    assert_eq!(trace["channels"]["Root.Bench.Arrival"], json!([0, 1, 1, 0]));
    assert_eq!(trace["can_buffers"][0]["peak_depth"], 2);
    let wire = trace["can_wire"].as_array().unwrap();
    assert_eq!(wire.len(), 6);
    assert_eq!(wire[0]["id"], 128);
    assert_eq!(wire[0]["direction"], "tx");
    assert_eq!(wire[0]["bits"], 135);
    assert_eq!(wire[1]["queued_s"], 0.00027);
    assert_eq!(wire[2]["end_s"], 0.00081);
    assert_eq!(trace["can"][0]["base_tick"], 0);
    assert_eq!(trace["can"][2]["base_tick"], 1);
    assert_eq!(trace["can"][2]["direction"], "rx");
}

#[test]
fn exact_bit_times_deliver_on_the_grid_without_pulling_later_requests_forward() {
    let mut f = file();
    f.scenario.duration_s = 0.012;
    // A two-byte standard frame takes 75 bits at 500 kbit/s, or 150 µs.
    for (start, arrival) in [
        (0.00885_f64.next_down(), 9),
        (0.00885, 9),
        (0.00885_f64.next_up(), 10),
    ] {
        let mut frame = rx(0, 0x123, false, start);
        frame.bytes = vec![1, 2];
        f.scenario.can.rx = vec![frame];
        let trace = run(&f).unwrap();
        let wire = trace.can_wire.iter().find(|w| w.id == 0x123).unwrap();
        assert_eq!(wire.bits, 75);
        assert_eq!(wire.end_s.total_cmp(&0.009), start.total_cmp(&0.00885));
        assert_eq!(
            trace.channels["Root.Bench.Arrival"][arrival],
            Value::m1_unsigned(arrival as u32)
        );
    }
}

#[test]
fn mixed_identifiers_arbitrate_by_prefix_and_each_bus_has_its_own_clock() {
    let mut f = file();
    f.simulation.buses.push(CanBus {
        bus: 1,
        bitrate_bps: 250_000,
    });
    let extended = (0x21 << 18) | 7;
    let high = (0x20 << 18) | 9;
    f.scenario.can.rx = vec![
        rx(0, extended, true, 0.0),
        rx(0, 0x21, false, 0.0),
        rx(0, high, true, 0.0),
        rx(1, 0x7ff, false, 0.0),
        rx(1, 0x1, false, 0.0001),
    ];
    let trace = run(&f).unwrap();
    let ids: Vec<_> = trace
        .can_wire
        .iter()
        .filter(|f| f.bus == 0)
        .take(4)
        .map(|f| f.id)
        .collect();
    assert_eq!(ids, [high, 0x21, extended, 0x80]);
    let bus: Vec<_> = trace.can_wire.iter().filter(|f| f.bus == 1).collect();
    assert_eq!(bus[0].start_s, 0.0);
    assert_eq!(bus[0].end_s, 0.00054);
    assert_eq!(bus[1].start_s, bus[0].end_s);
    assert_eq!(trace.can_wire[0].bits, 160);
    assert_eq!(trace.can_wire[0].end_s, 0.00032);
    assert_eq!(trace.can_buffers[0].received, 1);
    assert_eq!(
        trace
            .can_wire
            .iter()
            .filter(|f| f.direction == CanTransferDirection::Tx)
            .count(),
        4
    );
}

#[test]
fn unfinished_requests_have_projected_times_and_never_reach_the_receiver() {
    let mut f = file();
    f.scenario.duration_s = 0.001;
    f.scenario.can.rx = (0x100..0x106).map(|id| rx(0, id, false, 0.0)).collect();
    f.scenario.can.rx.push(rx(0, 0, false, 0.001));
    let trace = run(&f).unwrap();
    assert_eq!(trace.can_wire.len(), 7);
    assert_eq!(trace.can_wire.iter().filter(|f| f.completed).count(), 3);
    assert_eq!(trace.can_buffers[0].received, 2);
    assert_eq!(trace.can_buffers[0].consumed, 0);
    assert!(trace.can_wire[6].end_s > f.scenario.duration_s);
    assert_eq!(trace.to_aligned_json(), run(&f).unwrap().to_aligned_json());
}

#[test]
fn future_higher_priority_requests_wait_for_the_current_transfer() {
    let mut f = file();
    f.scenario.can.rx = vec![
        rx(0, 0x200, false, 0.0),
        rx(0, 0x10, false, 0.0003),
        rx(0, 0x400, false, 0.0),
    ];
    let trace = run(&f).unwrap();
    let ids: Vec<_> = trace.can_wire.iter().take(4).map(|f| f.id).collect();
    assert_eq!(ids, [0x80, 0x200, 0x10, 0x400]);
    assert_eq!(trace.can_wire[2].start_s, 0.00054);
    assert_eq!(
        trace.channels["Root.Bench.Arrival"][3],
        Value::m1_unsigned(2)
    );
}

#[test]
fn arbitration_is_optional_and_an_unconfigured_bus_keeps_immediate_delivery() {
    for buses in [
        vec![],
        vec![CanBus {
            bus: 1,
            bitrate_bps: 500_000,
        }],
    ] {
        let mut f = file();
        f.simulation.buses = buses;
        let trace = run(&f).unwrap();
        assert!(trace.can_wire.is_empty());
        assert_eq!(
            trace.channels["Root.Bench.Received"][0],
            Value::m1_unsigned(0x2f0)
        );
        assert_eq!(
            trace.channels["Root.Bench.Arrival"][0],
            Value::m1_unsigned(0)
        );
    }
}

#[test]
fn invalid_or_discarded_simulation_settings_fail_loudly() {
    for (bus, bitrate_bps) in [(3, 500_000), (0, 0), (0, 250_000)] {
        let mut f = file();
        f.simulation.buses[0] = CanBus { bus, bitrate_bps };
        assert!(run(&f).is_err());
    }
    let mut f = file();
    f.simulation.buses.push(f.simulation.buses[0].clone());
    assert!(run(&f).unwrap_err().to_string().contains("duplicate"));
    let toml = include_str!("fixtures/can-bench/scenario.toml");
    assert!(
        Scenario::from_toml_str(toml)
            .unwrap_err()
            .to_string()
            .contains("ScenarioFile")
    );
    assert!(ScenarioFile::from_toml_str(&toml.replace("bitrate_bps", "bitrate")).is_err());
}
