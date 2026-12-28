// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit, run-local models for synthetic bench tests.

use crate::inputs::InputScope;
use crate::{Env, EvalError, InitialValue, InputDiagnostics, InputSeries, Trace, Value};
use m1_typecheck::symbols::SymbolKind;
use m1_typecheck::types::ValueType;
use serde::Deserialize;

/// Optional virtual hardware settings in a scenario or conformance file.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Simulation {
    /// Classic CAN buses that model arbitration and serialization delay.
    pub buses: Vec<CanBus>,
    /// Inputs or feedback channels with measurement error.
    pub sensors: Vec<Sensor>,
    /// Feedback channels driven from a command on the previous tick.
    pub actuators: Vec<Actuator>,
    /// Exact byte-sequence responses on virtual RS232 ports.
    pub serial_devices: Vec<SerialDevice>,
}

/// The bus number must refer to one of the catalogue's CAN buses. When a
/// script supplies a bit rate through CanComms.Init, both rates must agree.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanBus {
    pub bus: i32,
    pub bitrate_bps: u32,
}

/// Add deterministic measurement error to an input or an actuator's feedback.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sensor {
    pub channel: String,
    #[serde(default)]
    pub seed: u64,
    #[serde(default)]
    pub noise_amplitude: f64,
    #[serde(default)]
    pub drift_per_s: f64,
    #[serde(default)]
    pub bias: f64,
}

/// First-order response to the command observed at the end of the prior tick.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Actuator {
    pub command: String,
    pub feedback: String,
    #[serde(default)]
    pub initial: f64,
    #[serde(default = "unity")]
    pub gain: f64,
    #[serde(default)]
    pub offset: f64,
    #[serde(default)]
    pub time_constant_s: f64,
}

fn unity() -> f64 {
    1.0
}

/// One deterministic, exact-match virtual serial request and reply.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerialDevice {
    pub port: i32,
    pub request: Vec<u8>,
    pub response: Vec<u8>,
    #[serde(default)]
    pub delay_s: f64,
}

/// An observation before an explicit override or a script write. For an
/// actuator, input is the previous tick's command (absent at initialization).
/// For a sensor, input is the value before bias, drift and noise.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SignalSample {
    pub tick: usize,
    pub kind: &'static str,
    pub channel: String,
    pub source: Option<String>,
    pub input: Option<f64>,
    pub value: f32,
}

struct Feedback<'a> {
    config: &'a Actuator,
    command: String,
    feedback: String,
    alpha: f64,
    last_command: Option<f64>,
    position: f64,
}

pub(crate) struct Signals<'a> {
    sensors: Vec<(String, &'a Sensor)>,
    actuators: Vec<Feedback<'a>>,
}

fn invalid(detail: impl Into<String>) -> EvalError {
    EvalError::TypeError {
        detail: detail.into(),
    }
}

fn float_channel(scope: &InputScope<'_>, path: &str) -> Result<(), EvalError> {
    if !scope
        .loaded
        .project
        .symbols()
        .get(path)
        .is_some_and(|symbol| {
            symbol.kind == SymbolKind::Channel && symbol.value_type == ValueType::Float
        })
    {
        return Err(invalid(format!(
            "simulation target {path:?} must be a FloatingPoint channel"
        )));
    }
    Ok(())
}

impl<'a> Signals<'a> {
    pub fn new(
        config: &'a Simulation,
        scope: &InputScope<'_>,
        diagnostics: &mut InputDiagnostics,
        inputs: &[(String, &InputSeries)],
        initial: &[(String, &InitialValue)],
        dt: f64,
    ) -> Result<Self, EvalError> {
        let mut actuators = Vec::new();
        for (feedback, actuator) in scope.bind(
            diagnostics,
            "actuator_feedback",
            &config.actuators,
            |a| &a.feedback,
            true,
        )? {
            float_channel(scope, &feedback)?;
            if inputs.iter().any(|(path, _)| path == &feedback)
                || initial.iter().any(|(path, _)| path == &feedback)
            {
                return Err(invalid(format!(
                    "actuator feedback {feedback:?} already has a scenario input or initial state; set the actuator's initial value or use an override"
                )));
            }
            let (command, _) = scope
                .bind(
                    diagnostics,
                    "actuator_command",
                    std::slice::from_ref(actuator),
                    |a| &a.command,
                    true,
                )?
                .pop()
                .expect("one configured command");
            let symbol = scope
                .loaded
                .project
                .symbols()
                .get(&command)
                .expect("bound project symbol");
            if symbol.kind != SymbolKind::Channel
                || !matches!(
                    symbol.value_type,
                    ValueType::Float | ValueType::Integer | ValueType::Unsigned
                )
            {
                return Err(invalid(format!(
                    "actuator command {command:?} must be a numeric channel"
                )));
            }
            if ![
                actuator.initial,
                actuator.gain,
                actuator.offset,
                actuator.time_constant_s,
            ]
            .into_iter()
            .all(f64::is_finite)
                || actuator.time_constant_s < 0.0
            {
                return Err(invalid(format!(
                    "actuator {feedback:?} needs finite parameters and a non-negative time_constant_s"
                )));
            }
            actuators.push(Feedback {
                config: actuator,
                command,
                feedback,
                alpha: dt / (dt + actuator.time_constant_s),
                last_command: None,
                position: actuator.initial,
            });
        }
        let sensors = scope.bind(diagnostics, "sensor", &config.sensors, |s| &s.channel, true)?;
        for (channel, sensor) in &sensors {
            float_channel(scope, channel)?;
            if !inputs.iter().any(|(path, _)| path == channel)
                && !actuators.iter().any(|a| a.feedback == *channel)
            {
                return Err(invalid(format!(
                    "sensor {channel:?} needs a scenario input or actuator feedback on every tick"
                )));
            }
            if !sensor.noise_amplitude.is_finite()
                || sensor.noise_amplitude < 0.0
                || !sensor.drift_per_s.is_finite()
                || !sensor.bias.is_finite()
            {
                return Err(invalid(format!(
                    "sensor {channel:?} needs finite parameters and a non-negative noise_amplitude"
                )));
            }
        }
        Ok(Self { sensors, actuators })
    }

    pub fn seed(
        &self,
        env: &mut Env,
        tick: usize,
        now: f64,
        mut trace: Option<&mut Trace>,
    ) -> Result<(), EvalError> {
        for state in &self.actuators {
            let sample = SignalSample {
                tick,
                kind: "actuator",
                channel: state.feedback.clone(),
                source: Some(state.command.clone()),
                input: state.last_command,
                value: state.position as f32,
            };
            store(env, trace.as_deref_mut(), sample)?;
        }
        for (channel, sensor) in &self.sensors {
            let input = sample_value(env, channel)?;
            let value = input
                + sensor.bias
                + sensor.drift_per_s * now
                + sensor.noise_amplitude * noise(sensor.seed, tick);
            let sample = SignalSample {
                tick,
                kind: "sensor",
                channel: channel.clone(),
                source: None,
                input: Some(input),
                value: value as f32,
            };
            store(env, trace.as_deref_mut(), sample)?;
        }
        Ok(())
    }

    pub fn is_feedback(&self, channel: &str) -> bool {
        self.actuators.iter().any(|s| s.feedback == channel)
    }

    pub fn record_feedback(&self, env: &Env, trace: &mut Trace) {
        for state in &self.actuators {
            if !trace.has_channel_value_at_current_tick(&state.feedback)
                && let Some(value) = env.get(&state.feedback)
            {
                trace.record_external_channel(state.feedback.clone(), value.clone());
            }
        }
    }

    pub fn advance(&mut self, env: &Env) -> Result<(), EvalError> {
        for state in &mut self.actuators {
            let command = sample_value(env, &state.command)?;
            let target = command * state.config.gain + state.config.offset;
            state.position += state.alpha * (target - state.position);
            state.last_command = Some(command);
        }
        Ok(())
    }
}

fn sample_value(env: &Env, path: &str) -> Result<f64, EvalError> {
    let value = env
        .get(path)
        .ok_or_else(|| EvalError::MissingInput {
            channel: path.into(),
        })?
        .m1_scalar()?
        .as_f64();
    if !value.is_finite() {
        return Err(invalid(format!("simulation input {path:?} is not finite")));
    }
    Ok(value)
}

fn store(env: &mut Env, trace: Option<&mut Trace>, sample: SignalSample) -> Result<(), EvalError> {
    if !sample.value.is_finite() {
        return Err(invalid(format!(
            "{} {:?} produced a non-finite value at tick {}",
            sample.kind, sample.channel, sample.tick
        )));
    }
    env.set(sample.channel.clone(), Value::m1_float(sample.value));
    if let Some(trace) = trace {
        if let Some(debug) = trace.debug.as_deref_mut() {
            debug.reseed(&sample.channel);
        }
        trace.signal_samples.push(sample);
    }
    Ok(())
}

/// Counter-based SplitMix64 gives the same sample for startup and periodic
/// tick zero and is independent of declaration order or other sensors.
fn noise(seed: u64, tick: usize) -> f64 {
    let mut x = seed.wrapping_add(
        (tick as u64)
            .wrapping_add(1)
            .wrapping_mul(0x9e3779b97f4a7c15),
    );
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^= x >> 31;
    (x >> 11) as f64 / ((1u64 << 52) as f64) - 1.0
}
