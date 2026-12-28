// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit, run-local models for synthetic bench tests.

use serde::Deserialize;

/// Optional virtual hardware settings in a scenario or conformance file.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Simulation {
    /// Classic CAN buses that model arbitration and serialization delay.
    pub buses: Vec<CanBus>,
}

/// The bus number must refer to one of the catalogue's CAN buses. When a
/// script supplies a bit rate through CanComms.Init, both rates must agree.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanBus {
    pub bus: i32,
    pub bitrate_bps: u32,
}
