// SPDX-License-Identifier: GPL-3.0-or-later
//! Extract selected log inputs as a standalone JSON scenario.

use m1_eval::{Engine, InputKind, Log, M1Scalar, Scenario, Value};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, clap::Args)]
pub(super) struct ExtractArgs {
    /// Source log (.csv, or .ld with the ld feature).
    #[arg(long, value_name = "PATH")]
    log: PathBuf,

    /// Project for the engine log reader. CSV also works without a project.
    #[arg(long, value_name = "PATH")]
    project: Option<PathBuf>,

    /// Exact, case-sensitive log channel name. Repeat for each input to keep.
    #[arg(long = "channel", required = true, value_name = "NAME")]
    channels: Vec<String>,

    /// First instant to include, in log seconds.
    #[arg(long, value_name = "SECONDS")]
    start: f64,

    /// First instant to exclude, in log seconds.
    #[arg(long, value_name = "SECONDS")]
    end: f64,

    /// Scenario base tick rate in Hz.
    #[arg(long, value_name = "HZ")]
    rate_hz: f64,

    /// Run one function each tick. The default runs the whole project.
    #[arg(long, conflicts_with = "target", value_name = "NAME")]
    function: Option<String>,

    /// Compute this output channel and its dependencies each tick.
    #[arg(long, value_name = "CHANNEL")]
    target: Option<String>,

    /// Create a new scenario file ending in .json. Never overwrite a file.
    #[arg(long, value_name = "PATH")]
    out: PathBuf,
}

// Deliberately serialize only the scenario fields below. Log metadata includes
// paths, units and, for binary logs, driver and venue details.
#[derive(Serialize)]
struct Clip<'a> {
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'a str>,
    duration_s: f64,
    base_rate_hz: f64,
    inputs: Vec<Input<'a>>,
}

#[derive(Serialize)]
struct Input<'a> {
    channel: &'a str,
    series: Vec<(f64, Sample)>,
}

// JSON distinguishes integer and floating-point literals. The other M1
// families need the scenario parser's explicit typed syntax.
#[derive(Serialize)]
#[serde(untagged)]
enum Sample {
    Float(f32),
    Integer(i32),
    Unsigned { unsigned: u32 },
    Fixed { fixed_raw: i32 },
}

fn sample(value: &Value) -> Result<Sample, String> {
    match *value {
        Value::M1(M1Scalar::FloatingPoint(v)) if v.is_finite() => Ok(Sample::Float(v)),
        Value::M1(M1Scalar::Integer(v)) => Ok(Sample::Integer(v)),
        Value::M1(M1Scalar::UnsignedInteger(unsigned)) => Ok(Sample::Unsigned { unsigned }),
        Value::M1(M1Scalar::FixedPoint7dps(v)) => Ok(Sample::Fixed { fixed_raw: v.raw() }),
        _ => Err("selected samples must be finite M1 numbers".into()),
    }
}

pub(super) fn run(args: ExtractArgs) -> Result<(), String> {
    if !has_extension(&args.out, "json") {
        return Err("--out must name a new .json scenario".into());
    }
    if !args.start.is_finite()
        || !args.end.is_finite()
        || args.start < 0.0
        || args.end <= args.start
    {
        return Err("expected finite log seconds with 0 <= --start < --end".into());
    }
    // Match the runner's integer millihertz and rounded tick count.
    let millihertz = args.rate_hz * 1000.0;
    if !millihertz.is_finite()
        || millihertz.round() < 1.0
        || millihertz >= u64::MAX as f64
        || (millihertz - millihertz.round()).abs() >= 1e-6
    {
        return Err("--rate-hz must be positive and representable in whole millihertz".into());
    }
    if args
        .function
        .iter()
        .chain(&args.target)
        .any(|name| name.trim().is_empty())
    {
        return Err("--function and --target require a nonempty name".into());
    }

    // The shared importers can include arbitrary column names and raw values
    // in errors. Keep diagnostics independent of the unselected telemetry.
    let body = if has_extension(&args.log, "csv") && args.project.is_none() {
        let text =
            fs::read_to_string(&args.log).map_err(|e| format!("cannot read CSV log ({e})"))?;
        let log = Log::from_csv(&text, "").map_err(|_| {
            "invalid CSV log (check the time header, unique columns, increasing times and numeric cells)"
        })?;
        scenario_json(&args, &log)?
    } else {
        if has_extension(&args.log, "ld") {
            if !cfg!(feature = "ld") {
                return Err("binary .ld logs require a build with --features ld".into());
            }
        } else if !has_extension(&args.log, "csv") {
            return Err("--log must name a .csv or .ld file".into());
        }
        let project = super::resolve_project(args.project.clone())
            .map_err(|error| format!("project discovery failed: {error}"))?
            .ok_or("no Project.m1prj found for log import (pass --project or set $M1_PROJECT)")?;
        let mut engine =
            Engine::load(&project, None).map_err(|_| "cannot load the project for log import")?;
        engine
            .load_log(&args.log)
            .map_err(|_| "cannot read or decode the log")?;
        scenario_json(&args, engine.log().ok_or("no log attached")?)?
    };
    super::write_new(&args.out, &body)
}

fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension()
        .is_some_and(|s| s.eq_ignore_ascii_case(ext))
}

fn scenario_json(args: &ExtractArgs, log: &Log) -> Result<String, String> {
    if args.end > log.duration_s() {
        return Err("--end exceeds the last recorded timestamp".into());
    }
    let duration_s = window_duration(args.start, args.end, args.rate_hz);
    let ticks = (duration_s * args.rate_hz).round();
    if !ticks.is_finite() || ticks < 1.0 || ticks >= usize::MAX as f64 {
        return Err("the window and rate must produce a valid, nonempty tick grid".into());
    }
    let mut selected = BTreeMap::new();
    for channel in &args.channels {
        if channel.trim().is_empty() || channel.contains(char::REPLACEMENT_CHARACTER) {
            return Err("--channel requires an unambiguous, nonempty name".into());
        }
        if selected.insert(channel.as_str(), None).is_some() {
            return Err("duplicate --channel argument".into());
        }
    }
    // Log::series_for returns the first match. Binary logs can contain more
    // than one match for a name, so count those before selecting any values.
    for input in &log.channels {
        if let Some(slot) = selected.get_mut(input.channel.as_str())
            && slot.replace(&input.kind).is_some()
        {
            return Err("a requested channel occurs more than once in the log".into());
        }
    }
    let mut inputs = Vec::with_capacity(selected.len());
    for (channel, kind) in selected {
        let Some(InputKind::Series(points)) = kind else {
            return Err(format!("no recorded series for --channel {channel:?}"));
        };
        // Never backfill a missing start value from a future sample. Take
        // exactly one value at or before start, then keep (start, end).
        let split = points.partition_point(|(t, _)| *t <= args.start);
        let Some((_, held)) = points[..split].last() else {
            return Err(format!(
                "--channel {channel:?} has no value at or before --start"
            ));
        };
        let mut series = vec![(0.0, sample(held)?)];
        for (t, v) in points[split..].iter().take_while(|(t, _)| *t < args.end) {
            let elapsed = rebase(*t, args.start, args.rate_hz, ticks as usize);
            series.push((elapsed, sample(v)?));
        }
        inputs.push(Input { channel, series });
    }
    let (mode, target) = match (&args.function, &args.target) {
        (Some(name), _) => ("function", Some(name.as_str())),
        (_, Some(name)) => ("cone", Some(name.as_str())),
        _ => ("whole-project", None),
    };
    let clip = Clip {
        mode,
        target,
        duration_s,
        base_rate_hz: args.rate_hz,
        inputs,
    };
    let mut body =
        serde_json::to_string_pretty(&clip).map_err(|_| "cannot encode scenario JSON")?;
    // A one-ULP change to a keyframe or duration can change a held value or
    // the number of ticks. Check the actual scenario reader before writing.
    let timing_error = "cannot preserve the selected scenario time grid";
    let parsed = Scenario::from_json_str(&body).map_err(|_| timing_error)?;
    if parsed.duration_s != duration_s
        || parsed.base_rate_hz != args.rate_hz
        || parsed.inputs.len() != clip.inputs.len()
    {
        return Err(timing_error.into());
    }
    for (input, decoded) in clip.inputs.iter().zip(&parsed.inputs) {
        let InputKind::Series(points) = &decoded.kind else {
            return Err(timing_error.into());
        };
        if !input
            .series
            .iter()
            .map(|p| p.0)
            .eq(points.iter().map(|p| p.0))
        {
            return Err(timing_error.into());
        }
    }
    body.push('\n');
    Ok(body)
}

// Subtract the decimal clock readings at their common precision. For example,
// 1.15 - 1.0 as binary64 falls below 1.5 ticks at 10 Hz. The conversion is
// once per window, independent of the rate and number of samples.
fn decimal_span(start: f64, end: f64) -> Option<f64> {
    let start = start.to_string();
    let end = end.to_string();
    let places = |s: &str| s.split_once('.').map_or(0, |(_, frac)| frac.len());
    let scale = places(&start).max(places(&end));
    let units = |s: &str| {
        let digits = s.replace('.', "").parse::<u128>().ok()?;
        digits.checked_mul(10_u128.checked_pow((scale - places(s)) as u32)?)
    };
    let delta = units(&end)?.checked_sub(units(&start)?)?;
    format!("{delta}e-{scale}").parse().ok()
}

fn window_duration(start: f64, end: f64, rate_hz: f64) -> f64 {
    let duration = if start == 0.0 {
        end
    } else {
        // Widely separated exponents need no cancellation correction.
        decimal_span(start, end).unwrap_or(end - start)
    };
    let ticks = duration * rate_hz;
    let half = ticks.floor() + 0.5;
    // A half-tick encoded as seconds can multiply back to just below the
    // tie. Compare in relative seconds because two distinct boundaries can
    // have the same absolute timestamp on a long log clock.
    if half.fract() == 0.5 && ticks < half && duration == half / rate_hz {
        duration.next_up()
    } else {
        duration
    }
}

fn rebase(time: f64, start: f64, rate_hz: f64, ticks: usize) -> f64 {
    if start == 0.0 {
        return time;
    }
    // Find the first tick that sees this sample on the original log clock.
    // The runner divides the integer index by the rate. Multiplying a
    // rounded elapsed time by the rate is not an exact inverse. Search in
    // at most usize::BITS comparisons without materializing the grid.
    let at = |i: usize| i as f64 / rate_hz;
    let (mut low, mut high) = (0, ticks);
    while low < high {
        let mid = low + (high - low) / 2;
        if start + at(mid) < time {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    // Keep off-grid times between the same two ticks even if subtracting
    // the start rounds onto a boundary. An exact hit belongs on that tick.
    let elapsed = time - start;
    let earliest = low.checked_sub(1).map_or(0.0, |i| at(i).next_up());
    if low == ticks {
        return elapsed.max(earliest);
    }
    let tick = at(low);
    if start + tick == time {
        tick
    } else {
        elapsed.clamp(earliest, tick.next_down().max(earliest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use m1_eval::RunMode;

    fn project(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .join("Project.m1prj")
    }

    fn args(dir: &Path) -> ExtractArgs {
        ExtractArgs {
            log: dir.join("private.csv"),
            project: None,
            channels: vec!["Root.Demo.Speed".into()],
            start: 1.0,
            end: 1.4,
            rate_hz: 10.0,
            function: None,
            target: None,
            out: dir.join("clip.json"),
        }
    }

    #[test]
    fn cli_requires_explicit_selection_window_rate_and_destination() {
        use clap::{Parser, error::ErrorKind};
        let required = [
            "m1-eval",
            "extract",
            "--log",
            "run.csv",
            "--channel",
            "Speed",
            "--start",
            "0",
            "--end",
            "1",
            "--rate-hz",
            "10",
            "--out",
            "clip.json",
        ];
        crate::Args::try_parse_from(required).unwrap();
        for index in (2..required.len()).step_by(2) {
            let mut argv = required.to_vec();
            argv.drain(index..index + 2);
            let error = crate::Args::try_parse_from(argv).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        }
        let both = required
            .into_iter()
            .chain(["--function", "F", "--target", "T"]);
        assert_eq!(
            crate::Args::try_parse_from(both).unwrap_err().kind(),
            ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn sparse_csv_replays_with_a_held_start_and_exact_tick_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let mut request = args(tmp.path());
        request.function = Some("Demo.Update".into());
        request.channels.push("Root.Demo.Gain".into());
        let out = request.out.clone();
        fs::write(
            &request.log,
            "time,Root.Demo.Speed,Root.Demo.Gain,Private Channel\n\
             s,rpm,Private Unit,V\n\
             0,71001,1,81001\n\
             0.83,4,,81002\n\
             1,,2.5,81003\n\
             1.1,8,,81004\n\
             1.24,6,,81005\n\
             1.4,71002,9.25,81006\n\
             3.9,71003,9.5,81007\n",
        )
        .unwrap();
        run(request).unwrap();
        let json = fs::read_to_string(&out).unwrap();
        for excluded in ["private.csv", "Private", "rpm", "7100", "8100", "9.25"] {
            assert!(!json.contains(excluded));
        }
        let scenario = Scenario::from_json_str(&json).unwrap();
        assert_eq!(scenario.mode, RunMode::Function("Demo.Update".into()));
        assert_eq!(scenario.duration_s, 0.4);
        assert_eq!(scenario.inputs.len(), 2);
        assert_eq!(scenario.inputs[0].channel, "Root.Demo.Gain");
        assert_eq!(
            scenario.inputs[1].kind,
            InputKind::Series(vec![
                (0.0, Value::m1_float(4.0)),
                (0.1, Value::m1_float(8.0)),
                (0.24, Value::m1_float(6.0)),
            ])
        );
        let engine = Engine::load(&project("mini"), None).unwrap();
        let trace = engine.run(&scenario).unwrap();
        assert_eq!(trace.time, [0.0, 0.1, 0.2, 0.3]);
        assert_eq!(
            trace.channels["Root.Demo.Output"],
            [10.0, 20.0, 20.0, 15.0].map(Value::m1_float)
        );

        // Changing the request order or reading through Engine must not
        // change a single byte of the exported scenario.
        let mut second = args(tmp.path());
        second.project = Some(project("mini"));
        second.function = Some("Demo.Update".into());
        second.channels.insert(0, "Root.Demo.Gain".into());
        second.out = tmp.path().join("second.JSON");
        run(second).unwrap();
        assert_eq!(
            fs::read_to_string(tmp.path().join("second.JSON")).unwrap(),
            json
        );
    }

    #[test]
    fn recurring_decimal_times_do_not_delay_samples_after_json_parsing() {
        use std::fmt::Write;
        let tmp = tempfile::tempdir().unwrap();
        for rate in [60, 333] {
            let mut request = args(tmp.path());
            request.end = 2.0;
            request.rate_hz = f64::from(rate);
            let mut csv = String::from("time,Root.Demo.Speed\n");
            for i in 0..=rate {
                let time = 1.0 + f64::from(i) / request.rate_hz;
                writeln!(csv, "{time},{i}").unwrap();
            }
            let log = Log::from_csv(&csv, "").unwrap();
            let body = scenario_json(&request, &log).unwrap();
            let scenario = Scenario::from_json_str(&body).unwrap();
            for i in 0..rate {
                let time = f64::from(i) / scenario.base_rate_hz;
                assert_eq!(scenario.inputs[0].sample(time), Value::m1_float(i as f32));
            }
        }
        // With no subtraction, a timestamp just after a tick stays after it.
        let after = 0.1_f64.next_up();
        assert_eq!(rebase(after, 0.0, 10.0, 10), after);
    }

    #[test]
    fn evaluator_rounds_half_tick_windows_up_after_extraction() {
        let tmp = tempfile::tempdir().unwrap();
        let prj = project("mini");
        let engine = Engine::load(&prj, Some(&prj.with_file_name("parameters.m1cfg"))).unwrap();
        let log = Log::from_csv("time,Root.Demo.Speed\n0,2\n2,4\n", "").unwrap();
        for (start, end, rate_hz, count) in [
            (0.0, 0.014285714285714285, 35.0, 1),
            (0.0, 0.15, 10.0, 2),
            (1.0, 1.15, 10.0, 2),
            (1.0, 1.15_f64.next_down(), 10.0, 1),
            (0.1, 0.15, 10.0, 1),
            (0.02, 0.57, 10.0, 6),
            (0.0, 0.145, 100.0, 15),
            (1.0, 1.145, 100.0, 15),
            (0.0, 0.145_f64.next_down(), 100.0, 14),
        ] {
            let request = ExtractArgs {
                start,
                end,
                rate_hz,
                function: Some("Demo.Update".into()),
                ..args(tmp.path())
            };
            let body = scenario_json(&request, &log).unwrap();
            let scenario = Scenario::from_json_str(&body).unwrap();
            let trace = engine.run(&scenario).unwrap();
            assert_eq!(trace.time.len(), count, "[{start}, {end}) at {rate_hz} Hz");
            assert_eq!(
                trace.channels["Root.Demo.Output"],
                vec![Value::m1_float(5.0); count]
            );
        }
    }

    #[test]
    fn replay_observes_exact_and_adjacent_keyframes_on_the_correct_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let prj = project("mini");
        let engine = Engine::load(&prj, Some(&prj.with_file_name("parameters.m1cfg"))).unwrap();
        for (start, end, rate_hz, change, first_tick) in [
            (0.0, 0.05, 100.0, 0.03, 3),
            (0.0, 0.05, 100.0, 0.030000000000000002, 4),
            (1.0, 1.5, 10.0, 1.2, 2),
            (1.0, 1.5, 10.0, 1.2_f64.next_up(), 3),
            // This time minus 0.022 rounds back to exactly 0.1.
            (0.022, 0.522, 10.0, 0.12200000000000001, 2),
        ] {
            let request = ExtractArgs {
                start,
                end,
                rate_hz,
                function: Some("Demo.Update".into()),
                ..args(tmp.path())
            };
            let csv = format!("time,Root.Demo.Speed\n0,2\n{change},3\n2,4\n");
            let log = Log::from_csv(&csv, "").unwrap();
            let body = scenario_json(&request, &log).unwrap();
            let scenario = Scenario::from_json_str(&body).unwrap();
            let trace = engine.run(&scenario).unwrap();
            assert_eq!(trace.time.len(), 5);
            for (index, time) in trace.time.iter().enumerate() {
                let speed = trace.channels["Root.Demo.Speed"][index].clone();
                assert_eq!(speed, log.channels[0].sample(start + time));
                assert_eq!(
                    speed,
                    Value::m1_float(if index < first_tick { 2.0 } else { 3.0 })
                );
            }
        }
    }

    #[test]
    fn sparse_extraction_does_not_materialize_the_replay_grid() {
        let tmp = tempfile::tempdir().unwrap();
        let request = ExtractArgs {
            start: 1_000_000_000.0,
            end: 1_000_000_001.0,
            rate_hz: 1_000_000_000.0,
            ..args(tmp.path())
        };
        let log = Log::from_csv(
            "time,Root.Demo.Speed\n1000000000,2\n1000000000.5,3\n1000000001,4\n",
            "",
        )
        .unwrap();
        let body = scenario_json(&request, &log).unwrap();
        let scenario = Scenario::from_json_str(&body).unwrap();
        assert_eq!(scenario.duration_s, 1.0);
        assert_eq!(scenario.base_rate_hz, request.rate_hz);
        let InputKind::Series(points) = &scenario.inputs[0].kind else {
            panic!("expected a series");
        };
        assert_eq!(points.len(), 2);
        // The absolute clock first reaches 1000000000.5 at tick 499999941.
        for index in [499_999_940, 499_999_941, 500_000_000] {
            let time = f64::from(index) / scenario.base_rate_hz;
            assert_eq!(
                scenario.inputs[0].sample(time),
                log.channels[0].sample(request.start + time)
            );
        }
        #[cfg(target_pointer_width = "64")]
        {
            // The inverse (change - start) * rate rounds to a half tick here,
            // even though the change falls exactly on a runner tick.
            let index = 3_989_769_169_664_532_usize;
            let rate = 1e15;
            let change = 4.011769169664532;
            assert_eq!(rebase(change, 0.022, rate, index + 2), index as f64 / rate);
        }
    }

    #[test]
    fn cone_and_default_whole_project_clips_drive_the_existing_runners() {
        let tmp = tempfile::tempdir().unwrap();
        let log = Log::from_csv("time,Root.Chain.Raw,Root.MR.Seed\n1,3,4\n1.4,5,6\n", "").unwrap();
        for (fixture, input, target, output, expected) in [
            (
                "cone",
                "Root.Chain.Raw",
                Some("Root.Chain.Final"),
                "Root.Chain.Final",
                40.0,
            ),
            ("multirate", "Root.MR.Seed", None, "Root.MR.Fast Out", 90.0),
        ] {
            let mut request = args(tmp.path());
            request.channels = vec![input.into()];
            request.target = target.map(String::from);
            request.rate_hz = 100.0;
            let body = scenario_json(&request, &log).unwrap();
            assert_eq!(body.contains("\"target\""), target.is_some());
            let scenario = Scenario::from_json_str(&body).unwrap();
            let engine = Engine::load(&project(fixture), None).unwrap();
            let trace = engine.run(&scenario).unwrap();
            assert_eq!(trace.channels[output], vec![Value::m1_float(expected); 40]);
        }
    }

    #[test]
    fn names_are_literal_unique_and_case_sensitive() {
        let tmp = tempfile::tempdir().unwrap();
        let mut request = args(tmp.path());
        let mut log =
            Log::from_csv("time,\"Engine Speed, A\",Engine Speed\n0,1,2\n2,3,4\n", "").unwrap();
        for name in ["", " ", "engine speed", "Speed", "Engine*", "Engine Speed "] {
            request.channels = vec![name.into()];
            assert!(scenario_json(&request, &log).is_err());
        }
        request.channels = vec!["Engine Speed, A".into()];
        let body = scenario_json(&request, &log).unwrap();
        let scenario = Scenario::from_json_str(&body).unwrap();
        assert_eq!(scenario.inputs[0].channel, "Engine Speed, A");
        assert_eq!(scenario.inputs[0].sample(0.0), Value::m1_float(1.0));
        request.channels.push("Engine Speed, A".into());
        assert!(scenario_json(&request, &log).is_err());
        request.channels.pop();
        // The CSV importer catches duplicate headers. Binary logs can still
        // contain duplicate channel names.
        log.channels.push(log.channels[0].clone());
        assert!(scenario_json(&request, &log).is_err());
    }

    #[cfg(not(feature = "ld"))]
    #[test]
    fn binary_log_requires_the_feature_before_project_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let mut request = args(tmp.path());
        request.log.set_extension("LD");
        assert!(run(request).unwrap_err().contains("--features ld"));
    }

    #[cfg(feature = "ld")]
    #[test]
    fn binary_log_preserves_signed_samples_and_excludes_metadata() {
        use motec_i2::{ChannelMetadata, Datatype, Header, LDWriter, Sample};

        let tmp = tempfile::tempdir().unwrap();
        let mut request = args(tmp.path());
        request.log.set_extension("LD");
        request.project = Some(project("mini"));
        request.function = Some("Demo.Update".into());
        request.channels.push("Root.Sibling".into());
        request.start = 0.05;
        request.end = 0.3;
        request.rate_hz = 20.0;
        let header = Header {
            channel_meta_ptr: 0x3448, // LDWriter's fixed first channel offset.
            channel_data_ptr: 0,
            event_ptr: 0,
            device_serial: 42,
            device_type: "M1".into(),
            device_version: 1,
            num_channels: 2,
            date_string: "01/01/2026".into(),
            time_string: "00:00:00".into(),
            driver: "Private Driver".into(),
            vehicleid: String::new(),
            venue: "Private Track".into(),
            session: String::new(),
            short_comment: String::new(),
        };
        let speed = ChannelMetadata {
            prev_addr: 0,
            next_addr: 0,
            data_addr: 0,
            data_count: 0,
            datatype: Datatype::I16,
            sample_rate: 10,
            offset: 0,
            mul: 1,
            scale: 1,
            dec_places: 1,
            name: "Root.Demo.Speed".into(),
            short_name: "Speed".into(),
            unit: "rpm".into(),
        };
        let sibling = ChannelMetadata {
            name: "Root.Sibling".into(),
            datatype: Datatype::I32,
            dec_places: 0,
            ..speed.clone()
        };
        let mut file = fs::File::create(&request.log).unwrap();
        LDWriter::new(&mut file, header)
            .with_channel(speed, [40, 80, 60, 90].map(Sample::I16).into())
            .with_channel(
                sibling,
                [16_777_217, i32::MIN, i32::MAX, 0].map(Sample::I32).into(),
            )
            .write()
            .unwrap();
        drop(file);
        run(request).unwrap();
        let body = fs::read_to_string(tmp.path().join("clip.json")).unwrap();
        assert!(!body.contains("Private"));
        assert!(!body.contains("rpm"));
        let scenario = Scenario::from_json_str(&body).unwrap();
        assert_eq!(
            scenario.inputs[1].kind,
            InputKind::Series(vec![
                (0.0, Value::m1_integer(16_777_217)),
                (0.05, Value::m1_integer(i32::MIN)),
                (0.15, Value::m1_integer(i32::MAX)),
            ])
        );
        let prj = project("mini");
        let cfg = prj.with_file_name("parameters.m1cfg");
        let engine = Engine::load(&prj, Some(&cfg)).unwrap();
        assert_eq!(
            engine.run(&scenario).unwrap().channels["Root.Demo.Output"],
            [10.0, 20.0, 20.0, 15.0, 15.0].map(Value::m1_float)
        );
    }

    #[test]
    fn invalid_windows_grids_and_data_leave_no_file_or_raw_telemetry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("clip.json");
        let check = |request: ExtractArgs, csv: &str| {
            fs::write(&request.log, csv).unwrap();
            let err = run(request).unwrap_err();
            assert!(!err.contains("Private"));
            assert!(!err.contains("sensitive"));
            assert!(!path.exists());
        };
        for (start, end, rate_hz) in [
            (-1.0, 2.0, 10.0),
            (1.0, 1.0, 10.0),
            (1.1, 1.0, 10.0),
            (0.0, 2.1, 10.0),
            (f64::NAN, 1.0, 10.0),
            (0.0, f64::INFINITY, 10.0),
            (0.0, 0.01, 10.0),
            (0.0, 1.0, 0.0),
            (0.0, 1.0, f64::NAN),
            (0.0, 1.0, 10.0001),
        ] {
            check(
                ExtractArgs {
                    start,
                    end,
                    rate_hz,
                    ..args(tmp.path())
                },
                "time,Root.Demo.Speed\n0,1\n2,2\n",
            );
        }
        for csv in [
            "time,Root.Demo.Speed\n1.1,1\n2,2\n",
            "time,Root.Demo.Speed\n0,NaN\n2,2\n",
            "time,Root.Demo.Speed\n0,1\n1.2,inf\n2,2\n",
            "time,Root.Demo.Speed\n0,1\n0,2\n2,3\n",
            "time,Root.Demo.Speed,Private\n0,1,sensitive\n2,2,3\n",
            "time,Root.Demo.Speed,Private,Private\n0,1,2,3\n2,2,3,4\n",
        ] {
            check(args(tmp.path()), csv);
        }
    }

    #[test]
    fn output_is_private_and_create_only() {
        let tmp = tempfile::tempdir().unwrap();
        let request = args(tmp.path());
        let path = request.out.clone();
        fs::write(&request.log, "time,Root.Demo.Speed\n0,1\n2,2\n").unwrap();
        run(request).unwrap();
        let original = fs::read(&path).unwrap();
        let mut replacement = args(tmp.path());
        replacement.function = Some("Demo.Update".into());
        assert!(run(replacement).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
            let mut link = args(tmp.path());
            link.out = tmp.path().join("link.json");
            symlink(&path, &link.out).unwrap();
            assert!(run(link).is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
        }
    }
}
