// SPDX-License-Identifier: GPL-3.0-or-later
//! m1-eval: a stepped evaluator for the MoTeC M1 scripting language.
#![doc = include_str!("../docs/library-api.md")]

pub mod error;
pub use error::EvalError;

pub mod value;
pub use value::{FixedPoint7dps, M1Scalar, M1ScalarKind, Value};

pub mod calib;
pub use calib::{AxisExtrapolation, CalAxis, CalAxisValues, CalTable, Calibration};

pub mod table;
pub use table::TableInput;

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod loader;
#[doc(hidden)]
pub use loader::{Loaded, load};

pub mod triggers;
#[doc(hidden)]
pub use triggers::TriggerMap;
pub use triggers::TriggerStatus;

pub mod schedule;
#[doc(hidden)]
pub use schedule::build_schedule_plan;
pub use schedule::{
    ReadyTiePolicy, ScheduleDependency, ScheduleMaturity, SchedulePlan, SchedulePlanEntry,
};

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod env;
pub use env::CallSite;
#[doc(hidden)]
pub use env::{Env, OpState, StateStore};

pub mod hardware;
pub use hardware::{
    AdapterReply, EvalPhase, EvalTime, HardwareAdapter, HardwareCall, HardwareProvenance,
    HardwareValueSource, ResolvedReceiver,
};

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod ident;
#[doc(hidden)]
pub use ident::{Target, classify};

pub mod trace;
pub use trace::{
    CanEvent, CanTransferDirection, DefaultedInput, ScheduleExecution, ScheduleInputProvenance,
    ScheduleInputSource, SerialDirection, SerialEvent, Trace,
};

pub use m1_can::{CanDbcSource, CanFrameFormat, CanRuntimeModel, runtime_model_loaded};

mod budget;
mod syntax;
mod virtual_can;
mod virtual_serial;

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod expr;
#[doc(hidden)]
pub use expr::{EvalCtx, eval, eval_at_time};

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod builtins;

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod stmt;
#[doc(hidden)]
pub use stmt::{exec, exec_at_time, exec_script, exec_script_at_time};

pub mod scenario;
pub use scenario::{
    CanRx, CanScenario, InitialValue, InputKind, InputSeries, IoSeries, RunMode, Scenario,
    SerialRx, SerialScenario,
};

pub mod log;
pub use log::{Log, LogMeta};

pub mod counterfactual;
pub use counterfactual::Override;

pub mod diff;
pub use diff::{ChannelDiff, Counterfactual, Diff};

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod summary;
#[doc(hidden)]
pub use summary::{IoSets, io_sets};

/// Unstable implementation API. See the crate-level migration guide.
#[doc(hidden)]
pub mod runner;
#[doc(hidden)]
pub use runner::{
    CounterfactualCfg, run_counterfactual, run_counterfactual_with_adapter, run_with_adapter,
};

pub mod coverage;
pub use coverage::{CoverageItem, CoverageReport, ItemKind, UnresolvedTrigger};

pub mod engine;
pub use engine::Engine;

pub mod conformance;
pub use conformance::{
    CONFORMANCE_SCHEMA_VERSION, ConformanceError, ConformanceFixture, ConformanceMismatch,
    ConformanceOptions, ConformanceReport, ExpectedChannelValue, ExpectedScheduleExecution,
    FixtureChannelValue, FixtureProvenance, FixtureRun, FixtureRunMode, FixtureStep, ProjectBundle,
    ProjectFileHash, ProvenanceKind, ValueTolerance, WireValue, run_conformance_fixture,
    run_conformance_suite,
};
