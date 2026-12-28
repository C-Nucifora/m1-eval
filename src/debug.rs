// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional execution history. Each reference points backwards to an event
//! actually observed on this run, including prior ticks and inline calls.

use crate::env::{CallSite, OpState};
use crate::expr::{EvalCtx, EvalRuntime};
use crate::{EvalPhase, Value};
use m1_core::{Field, Kind, Node};
use serde::Serialize;
use serde_json::Value as Json;
use std::collections::HashMap;

/// An execution event in an aligned trace. Byte offsets refer to the original
/// UTF-8 script, even inside an expanded block. The end offset is exclusive.
#[derive(Clone, Debug, Serialize)]
pub struct DebugEvent {
    pub tick: u64,
    pub phase: &'static str,
    pub script: String,
    pub offset: usize,
    pub end: usize,
    pub kind: &'static str,
    pub name: String,
    pub value: Json,
    /// Earlier indices in this same event array. Reads of external inputs and
    /// constants have no previous script writer.
    pub inputs: Vec<usize>,
}

#[derive(Clone, Debug)]
struct Site {
    script: String,
    offset: usize,
    end: usize,
    tick: u64,
    phase: &'static str,
}

impl Site {
    fn at(node: &Node, ctx: &EvalCtx, runtime: &EvalRuntime<'_>) -> Self {
        let range = node.byte_range();
        Self {
            script: ctx.script_name.to_owned(),
            offset: runtime.expansions.original_offset(ctx.depth, range.start),
            end: runtime.expansions.original_offset(ctx.depth, range.end),
            tick: runtime.time.base_tick,
            phase: match runtime.time.phase {
                EvalPhase::Startup => "startup",
                EvalPhase::Periodic => "periodic",
            },
        }
    }
}

/// Writes to locals belong to one invocation. Static slots persist for the
/// entire run and belong to a function, independent of the current call frame.
#[derive(Clone, Copy)]
pub(crate) enum Slot<'a> {
    Channel(&'a str),
    Local(&'a str),
    Static(&'a str, &'a str),
}

impl Slot<'_> {
    fn name(self) -> String {
        match self {
            Self::Channel(name) | Self::Local(name) | Self::Static(_, name) => name.to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
struct Expression {
    site: Site,
    depth: u32,
    kind: &'static str,
    name: String,
    inputs: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Recorder {
    pub events: Vec<DebugEvent>,
    expressions: Vec<Expression>,
    locals: Vec<HashMap<String, usize>>,
    channels: HashMap<String, usize>,
    statics: HashMap<(String, String), usize>,
    operators: HashMap<CallSite, Vec<usize>>,
    decisions: Vec<usize>,
}

fn scalar(value: &Value) -> Json {
    // Share the compatibility trace's binary32, fixed-point and enum spelling.
    serde_json::from_str(&crate::trace::value_json(value)).expect("scalar JSON")
}

impl Recorder {
    fn record(
        &mut self,
        site: &Site,
        kind: &'static str,
        name: String,
        value: Json,
        mut inputs: Vec<usize>,
    ) -> usize {
        if let Some(&control) = self.decisions.last()
            && !inputs.contains(&control)
        {
            inputs.push(control);
        }
        let id = self.events.len();
        self.events.push(DebugEvent {
            tick: site.tick,
            phase: site.phase,
            script: site.script.clone(),
            offset: site.offset,
            end: site.end,
            kind,
            name,
            value,
            inputs,
        });
        id
    }

    pub fn reseed(&mut self, path: &str) {
        self.channels.remove(path);
    }

    pub fn enter_script(&mut self, names: impl Iterator<Item = String>) {
        let mut frame = HashMap::new();
        if let Some(call) = self.expressions.last() {
            frame.extend(names.zip(call.inputs.iter().copied()));
        }
        self.locals.push(frame);
    }

    pub fn leave_script(&mut self) {
        if let Some(frame) = self.locals.pop()
            && let Some(&result) = frame.get("Out")
            && let Some(call) = self.expressions.last_mut()
        {
            call.inputs.push(result);
        }
    }

    fn writer(&self, slot: Slot<'_>) -> Option<usize> {
        match slot {
            Slot::Channel(name) => self.channels.get(name),
            Slot::Local(name) => self.locals.last()?.get(name),
            Slot::Static(function, name) => self.statics.get(&(function.into(), name.into())),
        }
        .copied()
    }

    pub fn read(&mut self, slot: Slot<'_>) {
        let writer = self.writer(slot);
        if let Some(frame) = self.expressions.last_mut() {
            frame.kind = "read";
            frame.name = slot.name();
            frame.inputs.extend(writer);
        }
    }

    fn write(&mut self, site: &Site, slot: Slot<'_>, value: &Value, inputs: Vec<usize>) {
        let kind = match slot {
            Slot::Channel(_) => "write",
            Slot::Local(_) => "local",
            Slot::Static(_, _) => "state",
        };
        let id = self.record(site, kind, slot.name(), scalar(value), inputs);
        match slot {
            Slot::Channel(name) => {
                self.channels.insert(name.into(), id);
            }
            Slot::Local(name) => {
                if let Some(frame) = self.locals.last_mut() {
                    frame.insert(name.into(), id);
                }
            }
            Slot::Static(function, name) => {
                self.statics.insert((function.into(), name.into()), id);
            }
        }
    }

    pub fn object_write(&mut self, path: &str, value: &Value) {
        if let Some(frame) = self.expressions.last() {
            let site = frame.site.clone();
            self.write(&site, Slot::Channel(path), value, frame.inputs.clone());
        }
    }

    pub fn operator(&mut self, key: &CallSite, state: &OpState) {
        let Some(frame) = self.expressions.last() else {
            return;
        };
        let site = frame.site.clone();
        let name = frame.name.clone();
        let mut inputs = frame.inputs.clone();
        inputs.extend(self.operators.remove(key).unwrap_or_default());
        let mut states = Vec::new();
        let mut add = |field: &str, value: Json| {
            states.push(self.record(
                &site,
                "state",
                format!("{name}.{field}"),
                value,
                inputs.clone(),
            ));
        };
        match state {
            OpState::Uninit => return,
            OpState::Filter { y } => add("y", scalar(&Value::m1_float(*y))),
            OpState::Integral { acc, prev_x } => {
                add("acc", scalar(&Value::m1_float(*acc)));
                add("prev_x", scalar(&Value::m1_float(*prev_x)));
            }
            OpState::Derivative { prev_x, prev_d } => {
                add("prev_x", scalar(&Value::m1_float(*prev_x)));
                add("prev_d", scalar(&Value::m1_float(*prev_d)));
            }
            OpState::DerivativeAdaptive {
                last_x,
                prev_d,
                elapsed,
            } => {
                add("last_x", scalar(&Value::m1_float(*last_x)));
                add("prev_d", scalar(&Value::m1_float(*prev_d)));
                add("elapsed", Json::from(*elapsed));
            }
            OpState::Timed {
                output,
                candidate,
                held,
            } => {
                add("output", Json::from(*output));
                add("candidate", Json::from(*candidate));
                add("held", Json::from(*held));
            }
            OpState::DebounceFilter { output, level } => {
                add("output", Json::from(*output));
                add("level", scalar(&Value::m1_float(*level)));
            }
            OpState::ChangeBy {
                prev_x,
                held,
                pending,
            } => {
                add("prev_x", scalar(&Value::M1(*prev_x)));
                add("held", Json::from(*held));
                add("pending", Json::from(*pending));
            }
            OpState::ChangeEdge { prev, held } => {
                add("prev", Json::from(*prev));
                add("held", Json::from(*held));
            }
            OpState::Timer { remaining, running } => {
                add("remaining", Json::from(*remaining));
                add("running", Json::from(*running));
            }
            OpState::SystemElapsed {
                previous_execution_s,
            } => add("previous_execution_s", Json::from(*previous_execution_s)),
        }
        if let Some(frame) = self.expressions.last_mut() {
            frame.inputs.extend(states.iter().copied());
        }
        self.operators.insert(key.clone(), states);
    }

    pub fn last(&self) -> Option<usize> {
        self.events.len().checked_sub(1)
    }

    pub fn leave_decision(&mut self) {
        self.decisions.pop();
    }
}

pub(crate) fn get<'a>(ctx: &'a mut EvalCtx<'_>) -> Option<&'a mut Recorder> {
    ctx.trace.as_deref_mut()?.debug.as_deref_mut()
}

pub(crate) fn begin(node: &Node, ctx: &mut EvalCtx, runtime: &EvalRuntime<'_>) {
    if ctx.trace.as_ref().is_none_or(|trace| trace.debug.is_none()) {
        return;
    }
    let site = Site::at(node, ctx, runtime);
    let depth = ctx.depth;
    let name = match node.kind() {
        Kind::CallExpression => node
            .child_by_field(Field::Function)
            .map(|n| n.text().to_owned()),
        Kind::BinaryExpression | Kind::UnaryExpression => node
            .child_by_field(Field::Operator)
            .map(|n| n.text().to_owned()),
        _ => None,
    }
    .unwrap_or_else(|| format!("{:?}", node.kind()));
    if let Some(debug) = get(ctx) {
        debug.expressions.push(Expression {
            site,
            depth,
            kind: "expression",
            name,
            inputs: Vec::new(),
        });
    }
}

pub(crate) fn finish(ctx: &mut EvalCtx, result: &Result<Value, crate::EvalError>) {
    let Some(debug) = get(ctx) else {
        return;
    };
    let Some(frame) = debug.expressions.pop() else {
        return;
    };
    let Ok(value) = result else {
        return;
    };
    let id = debug.record(
        &frame.site,
        frame.kind,
        frame.name,
        scalar(value),
        frame.inputs,
    );
    // An inline callee's statement expressions are independent of the caller.
    // Only the callee's actual Out assignment contributes a return value.
    if let Some(parent) = debug.expressions.last_mut()
        && parent.depth == frame.depth
    {
        parent.inputs.push(id);
    }
}

pub(crate) fn assignment(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &EvalRuntime<'_>,
    slot: Slot<'_>,
    has_rhs: bool,
    compound: bool,
) {
    if ctx.trace.as_ref().is_none_or(|trace| trace.debug.is_none()) {
        return;
    }
    let site = Site::at(node, ctx, runtime);
    let value = match slot {
        Slot::Local("Out") => ctx.env.get_out(),
        Slot::Local(name) => ctx.env.get_local(name),
        Slot::Static(owner, name) => ctx.env.get_static(owner, name),
        Slot::Channel(path) => ctx.env.get(path),
    };
    if let Some(debug) = ctx
        .trace
        .as_deref_mut()
        .and_then(|trace| trace.debug.as_deref_mut())
        && let Some(value) = value
    {
        let mut inputs = Vec::new();
        if has_rhs {
            inputs.extend(debug.last());
        }
        if compound {
            inputs.extend(debug.writer(slot));
        }
        debug.write(&site, slot, value, inputs);
    }
}

pub(crate) fn decision(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &EvalRuntime<'_>,
    name: &str,
    result: bool,
    subject: Option<usize>,
) {
    if ctx.trace.as_ref().is_none_or(|trace| trace.debug.is_none()) {
        return;
    }
    let site = Site::at(node, ctx, runtime);
    if let Some(debug) = get(ctx) {
        let mut inputs: Vec<_> = subject.into_iter().collect();
        if let Some(last) = debug.last()
            && Some(last) != subject
        {
            inputs.push(last);
        }
        let id = debug.record(
            &site,
            "decision",
            name.to_owned(),
            Json::from(result),
            inputs,
        );
        debug.decisions.push(id);
    }
}

/// A short-circuit operator or ternary makes its choice inside an expression.
/// Keep that choice in the result's inputs even if the right side is skipped.
pub(crate) fn expression_decision(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &EvalRuntime<'_>,
    name: &str,
    result: bool,
) {
    decision(node, ctx, runtime, name, result, None);
    if let Some(debug) = get(ctx)
        && let Some(&id) = debug.decisions.last()
        && let Some(expression) = debug.expressions.last_mut()
    {
        expression.inputs.push(id);
    }
}
