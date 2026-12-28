// SPDX-License-Identifier: GPL-3.0-or-later
//! Count the decisions a run takes against the complete set of loaded scripts.
//! The static [`crate::CoverageReport`] answers which constructs the evaluator supports.

use crate::{EvalCtx, EvalError};
use m1_core::{Field, Kind, Node};
use m1_typecheck::parsed::ParsedScript;
use serde::Serialize;
use std::collections::BTreeMap;

/// Outcome counts from one successful evaluation. Every decision has two outcomes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExecutionCoverage {
    /// Version of the JSON representation.
    pub schema_version: u32,
    /// Number of outcomes observed at least once.
    pub covered_outcomes: usize,
    /// All inventoried outcomes, including those in scripts that never ran.
    pub total_outcomes: usize,
    /// The loader requires unique script basenames.
    pub scripts: BTreeMap<String, ScriptCoverage>,
}

/// One source file, including functions outside the selected schedule or cone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScriptCoverage {
    /// Number of entries, including startup and inline calls.
    pub invocations: u64,
    /// Decisions sorted by source byte offset.
    pub decisions: Vec<DecisionCoverage>,
}

/// The condition or left operand that selected a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    /// An `if` or `else if` condition.
    If,
    /// A `when` clause tried by the interpreter.
    Is,
    /// The condition before `?`.
    Ternary,
    /// Left operand of `and` or `&&`. True evaluates the right side.
    And,
    /// Left operand of `or` or `||`. False evaluates the right side.
    Or,
}

/// One keyword or operator in the original, decoded script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DecisionCoverage {
    /// What the two counters describe.
    pub kind: DecisionKind,
    /// One-based line.
    pub line: u32,
    /// One-based column in Unicode scalar values.
    pub column: u32,
    /// Zero-based UTF-8 byte offset.
    pub byte_offset: usize,
    /// Number of times the condition or left operand evaluated to true.
    pub true_count: u64,
    /// Number of times the condition or left operand evaluated to false.
    pub false_count: u64,
}

// Anchor binary and ternary decisions at the operator itself. Nested expressions
// such as `a and b and c ? x : y` share their starting byte.
fn site<'a>(node: Node<'a>) -> Option<(DecisionKind, Node<'a>)> {
    Some(match node.kind() {
        Kind::IfStatement => (DecisionKind::If, node),
        Kind::IsClause => (DecisionKind::Is, node),
        Kind::TernaryExpression => (
            DecisionKind::Ternary,
            node.child_nodes().find(|n| n.kind() == Kind::Question)?,
        ),
        Kind::BinaryExpression => {
            let op = node.child_by_field(Field::Operator)?;
            match op.kind() {
                Kind::And | Kind::AmpAmp => (DecisionKind::And, op),
                Kind::Or | Kind::PipePipe => (DecisionKind::Or, op),
                _ => return None,
            }
        }
        _ => return None,
    })
}

pub(crate) struct Tracker {
    scripts: BTreeMap<String, ScriptCoverage>,
}

impl Tracker {
    /// Inventory first, then count during the evaluator's ordinary run. Dropping
    /// the tracker on error prevents an incomplete run from yielding a report.
    pub(crate) fn collect<T>(
        scripts: &[ParsedScript],
        run: impl FnOnce(&mut Self) -> Result<T, EvalError>,
    ) -> Result<(T, ExecutionCoverage), EvalError> {
        let mut tracker = Self {
            scripts: BTreeMap::new(),
        };
        for script in scripts {
            let mut decisions: Vec<_> = script
                .cst
                .root()
                .descendants()
                .filter_map(site)
                .map(|(kind, marker)| {
                    let start = marker.range().start;
                    DecisionCoverage {
                        kind,
                        line: start.line + 1,
                        column: start.column + 1,
                        byte_offset: marker.byte_range().start,
                        true_count: 0,
                        false_count: 0,
                    }
                })
                .collect();
            decisions.sort_unstable_by_key(|d| d.byte_offset);
            tracker.scripts.insert(
                crate::loader::script_basename(&script.name).to_owned(),
                ScriptCoverage {
                    invocations: 0,
                    decisions,
                },
            );
        }
        let result = run(&mut tracker)?;
        let mut report = ExecutionCoverage {
            schema_version: 1,
            covered_outcomes: 0,
            total_outcomes: 0,
            scripts: tracker.scripts,
        };
        for decision in report.scripts.values().flat_map(|s| &s.decisions) {
            report.covered_outcomes +=
                usize::from(decision.true_count > 0) + usize::from(decision.false_count > 0);
            report.total_outcomes += 2;
        }
        Ok((result, report))
    }

    pub(crate) fn enter_script(&mut self, name: &str) {
        if let Some(script) = self.scripts.get_mut(name) {
            script.invocations += 1;
        }
    }

    pub(crate) fn record(
        &mut self,
        ctx: &EvalCtx,
        node: &Node,
        outcome: bool,
        expansions: &crate::expansion::Expansions,
    ) -> Result<(), EvalError> {
        let Some(script) = self.scripts.get_mut(ctx.script_name) else {
            // Replay overrides are synthetic expressions. Any project functions
            // they call still execute under their own loaded script names.
            return Ok(());
        };
        let missing = || EvalError::UnsupportedConstruct {
            kind: format!("unmapped coverage decision in {}", ctx.script_name),
            at: node.byte_range().start,
        };
        let (kind, marker) = site(*node).ok_or_else(missing)?;
        let offset = expansions.original_offset(ctx.depth, marker.byte_range().start);
        let index = script
            .decisions
            .binary_search_by_key(&offset, |d| d.byte_offset)
            .map_err(|_| missing())?;
        let decision = &mut script.decisions[index];
        if decision.kind != kind {
            return Err(missing());
        }
        if outcome {
            decision.true_count += 1;
        } else {
            decision.false_count += 1;
        }
        Ok(())
    }
}
