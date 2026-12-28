// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve scenario bindings before any startup or periodic code runs.

use crate::{EvalError, InputSeries, Loaded, Target, Value, classify};
use m1_typecheck::symbols::SymbolKind;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};

/// Execution settings supplied by the caller, outside the scenario document.
/// A strict CI job cannot be relaxed by a setting in the scenario under test.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Reject unknown, non-value and duplicate targets in a scenario.
    pub strict_inputs: bool,
    /// Record per-expression values, branches and data dependencies.
    pub debug_trace: bool,
    /// Run-local models parsed from the scenario's optional simulation table.
    pub simulation: crate::Simulation,
    /// Last layer of explicit input replacements. Targets must always resolve.
    pub set_inputs: Vec<InputSeries>,
}

/// One input, override or initial value, in source order within its layer.
#[derive(Clone, Debug, Serialize)]
pub struct InputBinding {
    /// Input layer, log column, sensor, actuator command or feedback.
    pub kind: &'static str,
    /// The name used in the input document.
    pub name: String,
    /// Canonical project path. Unknown input names have no project path.
    pub path: Option<String>,
}

/// Input resolution is independent of consumption. A channel may resolve and
/// never be read. Defaulted reads include parameters with no calibration.
#[derive(Clone, Debug, Default, Serialize)]
pub struct InputDiagnostics {
    pub bindings: Vec<InputBinding>,
    pub resolved: BTreeSet<String>,
    pub unknown: BTreeSet<String>,
    pub defaulted: BTreeSet<String>,
}

/// The first scheduled function supplies the existing relative-name scope.
pub(crate) struct InputScope<'a> {
    pub loaded: &'a Loaded,
    pub group: Option<&'a str>,
    pub function: Option<&'a str>,
}

impl InputScope<'_> {
    fn canonical(&self, name: &str) -> Option<String> {
        let project = &self.loaded.project;
        let Target::Symbol(path) = classify(
            name,
            self.group,
            self.function,
            project,
            &HashMap::<String, Value>::new(),
        ) else {
            return None;
        };
        Some(path)
    }

    // Mirror the scalar read paths in expr::read_symbol_inner. A compound
    // hardware input or table may expose its reading through a Value child.
    fn is_value(&self, path: &str) -> bool {
        let symbols = self.loaded.project.symbols();
        let Some(symbol) = symbols.get(path) else {
            return false;
        };
        match symbol.kind {
            SymbolKind::Function | SymbolKind::Method => false,
            SymbolKind::Group if symbol.default_value.is_some() => true,
            SymbolKind::Object if crate::expr::has_determinate_default(symbol) => true,
            SymbolKind::Table | SymbolKind::Group | SymbolKind::Object => {
                symbols.get(&format!("{path}.Value")).is_some()
            }
            SymbolKind::Reference | SymbolKind::Other => {
                crate::expr::has_determinate_default(symbol)
            }
            SymbolKind::Parameter | SymbolKind::Channel | SymbolKind::Constant => true,
        }
    }

    /// Preserve pass-through channels for exploratory work and log replay.
    /// CI requires a concrete target, even if the input is never consumed.
    pub fn bind<'s, T>(
        &self,
        diagnostics: &mut InputDiagnostics,
        kind: &'static str,
        entries: &'s [T],
        name: impl Fn(&T) -> &str,
        strict: bool,
    ) -> Result<Vec<(String, &'s T)>, EvalError> {
        let mut seen = BTreeSet::new();
        let mut bound = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = name(entry);
            let canonical = self.canonical(name);
            let path = canonical.as_ref().filter(|path| self.is_value(path));
            if let Some(path) = path {
                if strict && !seen.insert(path.clone()) {
                    return Err(EvalError::TypeError {
                        detail: format!("duplicate {kind} target {path:?} after resolving aliases"),
                    });
                }
                diagnostics.resolved.insert(path.clone());
            } else if strict {
                return Err(EvalError::UnresolvedSymbol {
                    name: format!("{kind} target {name:?}"),
                });
            } else {
                diagnostics.unknown.insert(name.to_owned());
            }
            let path = path.cloned();
            bound.push((canonical.unwrap_or_else(|| name.to_owned()), entry));
            diagnostics.bindings.push(InputBinding {
                kind,
                name: name.to_owned(),
                path,
            });
        }
        Ok(bound)
    }
}
