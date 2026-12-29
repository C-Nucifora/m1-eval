// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic buffered-reception scripts, independent of a physical CAN device.

use m1_eval::{CanRx, Engine, Scenario, Value};
use serde_json::{Value as Json, json};
use std::path::Path;

fn engine(body: &str) -> Engine {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("Project.m1prj");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini/Project.m1prj"),
        &project,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("Demo.Update.m1scr"),
        format!("CanComms.Init(0,500);\n{body}\n"),
    )
    .unwrap();
    Engine::load(&project, None).unwrap()
}

fn scenario(extra: &str) -> Scenario {
    Scenario::from_toml_str(&format!(
        r#"
mode = "function"
target = "Demo.Update"
duration_s = 0.02
base_rate_hz = 100.0
{extra}
"#
    ))
    .unwrap()
}

fn frame(id: u32, time_s: f64, bytes: &[u8]) -> CanRx {
    CanRx {
        id,
        time_s,
        bus: 0,
        extended: id > 0x7ff,
        bytes: bytes.into(),
    }
}

#[test]
fn selective_reads_keep_skipped_frames_and_prior_success_after_a_miss() {
    let engine = engine(
        r#"
local h = CanComms.RxOpenStandardBuffered(0,true);
if (CanComms.RxFindMessage(h,0u,0,8,42u))
{
    Output = CanComms.GetID(h);
    CanComms.RxFindMessage(h,0x7FF,0,0,0u);
    FloatTarget = CanComms.GetID(h);
}
if (CanComms.RxMessage(h)) { Speed = CanComms.GetID(h); }
"#,
    );
    let mut run = scenario("");
    run.can.rx = vec![
        frame(1, 0.0, &[]),
        frame(2, 0.0, &[3]),
        frame(3, 0.0, &[42]),
        frame(4, 0.01, &[42]),
    ];
    let trace = engine.run(&run).unwrap();
    assert_eq!(
        trace.channels["Root.Demo.Output"],
        [Value::m1_float(3.0), Value::m1_float(4.0)]
    );
    assert_eq!(
        trace.channels["Root.Demo.FloatTarget"],
        trace.channels["Root.Demo.Output"]
    );
    assert_eq!(
        trace.channels["Root.Demo.Speed"],
        [Value::m1_float(1.0), Value::m1_float(2.0)]
    );
    assert_eq!(
        trace.can.iter().map(|f| f.frame_id).collect::<Vec<_>>(),
        [3, 1, 4, 2]
    );
    assert_eq!(trace.can_buffers.len(), 1);
    let stats = &trace.can_buffers[0];
    assert_eq!(
        (
            stats.received,
            stats.consumed,
            stats.depth,
            stats.peak_depth
        ),
        (4, 4, 0, 3)
    );
    assert_eq!(
        trace.to_aligned_json(),
        engine.run(&run).unwrap().to_aligned_json()
    );
}

#[test]
fn masked_extended_little_endian_and_standard_handles_are_independent() {
    let engine = engine(
        r#"
local a = CanComms.RxOpenStandardBuffered(0,0x120,0xF,true);
local b = CanComms.RxOpenExtendedBuffered(0,0x18FF00A0,0xF,false);
local c = CanComms.RxOpenStandardBuffered(0,true);
if (CanComms.RxFindMessage(a,0x123,0,0,0u)) { Speed = CanComms.GetID(a); }
if (CanComms.RxFindMessage(b,0u,56,8,7u)) { Output = CanComms.GetUnsignedInteger(b,56,8); }
if (CanComms.RxMessage(c)) { FloatTarget = CanComms.GetID(c); }
"#,
    );
    let mut run = scenario("");
    run.can.rx = vec![
        frame(0x111, 0.0, &[5]),
        frame(0x123, 0.0, &[6]),
        frame(0x18ff00a7, 0.0, &[7]),
    ];
    let trace = engine.run(&run).unwrap();
    assert_eq!(
        trace.channels["Root.Demo.Speed"][0],
        Value::m1_float(0x123 as f32)
    );
    assert_eq!(trace.channels["Root.Demo.Output"][0], Value::m1_float(7.0));
    assert_eq!(
        trace.channels["Root.Demo.FloatTarget"][0],
        Value::m1_float(0x111 as f32)
    );
    let received: Vec<_> = trace.can_buffers.iter().map(|s| s.received).collect();
    assert_eq!(received, [1, 1, 2]);
}

#[test]
fn pressure_includes_unpolled_frames_and_excludes_the_end_boundary() {
    let engine = engine(
        r#"
local h = CanComms.RxOpenStandardBuffered(0,true);
local idle = CanComms.RxOpenStandardBuffered(0,true);
if (CanComms.RxMessage(h)) { Output = CanComms.GetID(h); }
"#,
    );
    let mut run = scenario("");
    run.can.rx = (1..=33).map(|id| frame(id, 0.0, &[])).collect();
    run.can.rx.extend([
        frame(34, 0.015, &[]),
        frame(35, 0.019, &[]),
        frame(36, 0.02, &[]),
    ]);
    let trace = engine.run(&run).unwrap();
    assert_eq!(
        trace.channels["Root.Demo.Output"],
        [Value::m1_float(2.0), Value::m1_float(3.0)]
    );
    let aligned: Json = serde_json::from_str(&trace.to_aligned_json()).unwrap();
    assert_eq!(
        aligned["can_buffers"][0],
        json!({
            "handle":1,"bus":0,"capacity":32,"peak_depth":32,"depth":32,
            "received":35,"consumed":2,"dropped":1,"first_overflow_s":0.0
        })
    );
    assert_eq!(aligned["can_buffers"][1]["dropped"], 3);
    assert_eq!(aligned["can_buffers"][1]["consumed"], 0);
    let legacy: Json = serde_json::from_str(&trace.to_json()).unwrap();
    assert!(legacy.get("can_buffers").is_none());
}

#[test]
fn validating_overloads_precedes_scenario_overrides() {
    let run = scenario(
        r#"
[[io]]
call="CanComms.RxOpenStandardBuffered"
const={unsigned=7}
[[io]]
call="CanComms.RxOpenExtendedBuffered"
const={unsigned=9}
"#,
    );
    for (method, args, expected) in [
        ("RxOpenStandardBuffered", "0,true", 7.0),
        ("RxOpenStandardBuffered", "0,0u,0u,true", 7.0),
        ("RxOpenExtendedBuffered", "0,0u,0u,true", 9.0),
    ] {
        let test = engine(&format!("Output = CanComms.{method}({args});"));
        let trace = test.run(&run).unwrap();
        assert!(trace.can_buffers.is_empty());
        assert_eq!(
            trace.channels["Root.Demo.Output"][0],
            Value::m1_float(expected)
        );
    }
    for (method, args) in [
        ("RxOpenStandardBuffered", "0,true,true"),
        ("RxOpenStandardBuffered", "0,1"),
        ("RxOpenExtendedBuffered", "0,true"),
        ("RxOpenExtendedBuffered", "0,0u,false,true"),
    ] {
        let test = engine(&format!("Output = CanComms.{method}({args});"));
        assert!(
            test.run(&run).is_err(),
            "{method}({args}) bypassed checking"
        );
    }
}

#[test]
fn invalid_search_arguments_and_unbuffered_handles_fail_even_with_empty_bus() {
    for (open, args) in [
        ("RxOpenStandard(0,0u,0u,true)", "0u,0,0,0u"),
        ("RxOpenStandardBuffered(0,true)", "0u,63,2,1u"),
        ("RxOpenStandardBuffered(0,true)", "0u,0,33,0u"),
        ("RxOpenStandardBuffered(0,true)", "0u,0,1,2u"),
        ("RxOpenStandardBuffered(0,true)", "0x800,0,0,0u"),
    ] {
        let test = engine(&format!(
            "local h = CanComms.{open};\nCanComms.RxFindMessage(h,{args});"
        ));
        assert!(test.run(&scenario("")).is_err(), "{open}: {args}");
    }
}
