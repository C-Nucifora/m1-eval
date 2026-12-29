// SPDX-License-Identifier: GPL-3.0-or-later
//! Discrete-event arbitration on opt-in classic CAN buses. The request from
//! every script at one instant joins the same arbitration round.

use super::{Injection, can_model_error, validate_bus_number};
use crate::{CanBus, CanEvent, CanFrameFormat, CanTransferDirection, CanWireFrame, EvalError};
use std::collections::{BTreeMap, VecDeque};

pub(super) struct Arbitration {
    buses: BTreeMap<i32, Bus>,
    immediate: VecDeque<Injection>,
    duration_s: f64,
    wire: Vec<CanWireFrame>,
}

impl Arbitration {
    pub fn new(
        config: &[CanBus],
        frames: Vec<Injection>,
        duration_s: f64,
    ) -> Result<Self, EvalError> {
        let mut buses = BTreeMap::new();
        for cfg in config {
            validate_bus_number("simulation.buses", cfg.bus)?;
            if cfg.bitrate_bps == 0 {
                return Err(can_model_error(format!(
                    "simulation bus {} needs a positive bitrate_bps",
                    cfg.bus
                )));
            }
            if buses.insert(cfg.bus, Bus::new(cfg.bitrate_bps)).is_some() {
                return Err(can_model_error(format!(
                    "duplicate simulation bus {}",
                    cfg.bus
                )));
            }
        }
        let mut immediate = VecDeque::new();
        for frame in frames.into_iter().filter(|f| f.time_s < duration_s) {
            if let Some(bus) = buses.get_mut(&frame.bus) {
                bus.rx.push_back(frame);
            } else {
                immediate.push_back(frame);
            }
        }
        Ok(Self {
            buses,
            immediate,
            duration_s,
            wire: Vec::new(),
        })
    }

    pub fn bitrate(&self, bus: i32) -> Option<u32> {
        self.buses.get(&bus).map(|b| b.bitrate)
    }

    pub fn submit(&mut self, event: &CanEvent) {
        if event.direction == CanTransferDirection::Tx
            && let Some(bus) = self.buses.get_mut(&event.bus)
        {
            bus.tx.push_back(Injection {
                time_s: event.time.elapsed_s,
                bus: event.bus,
                frame_id: event.frame_id,
                format: event.format,
                bytes: event.bytes.clone(),
            });
        }
    }

    pub fn advance(&mut self, horizon: f64, out: &mut Vec<Injection>) {
        let first = out.len();
        while self.immediate.front().is_some_and(|f| f.time_s <= horizon) {
            out.push(self.immediate.pop_front().expect("checked front"));
        }
        for bus in self.buses.values_mut() {
            bus.advance(horizon, self.duration_s, out, &mut self.wire);
        }
        // Receivers use monotonically increasing cursors into this array.
        // Newly visible deliveries from independent buses can interleave.
        out[first..].sort_by(|left, right| left.time_s.total_cmp(&right.time_s));
    }

    pub fn finish(mut self, out: &mut Vec<Injection>) -> Vec<CanWireFrame> {
        // Queue the final tick's requests and project the drain time. Only
        // completed RX frames count toward in-run buffer pressure.
        self.advance(f64::INFINITY, out);
        self.wire
            .sort_by(|a, b| a.start_s.total_cmp(&b.start_s).then(a.bus.cmp(&b.bus)));
        self.wire
    }
}

struct Request {
    frame: Injection,
    direction: CanTransferDirection,
}

struct Bus {
    bitrate: u32,
    rx: VecDeque<Injection>,
    tx: VecDeque<Injection>,
    ready: BTreeMap<(u32, bool, u32), VecDeque<Request>>,
    in_flight: Option<Injection>,
    burst_start: f64,
    burst_bits: u64,
}

impl Bus {
    fn new(bitrate: u32) -> Self {
        Self {
            bitrate,
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            ready: BTreeMap::new(),
            in_flight: None,
            burst_start: 0.0,
            burst_bits: 0,
        }
    }

    fn free_at(&self) -> f64 {
        crate::hardware::add_intervals(self.burst_start, self.burst_bits, f64::from(self.bitrate))
    }

    fn next_request(&self) -> Option<(f64, CanTransferDirection)> {
        match (self.rx.front(), self.tx.front()) {
            (Some(rx), Some(tx)) if tx.time_s < rx.time_s => {
                Some((tx.time_s, CanTransferDirection::Tx))
            }
            (Some(rx), _) => Some((rx.time_s, CanTransferDirection::Rx)),
            (None, Some(tx)) => Some((tx.time_s, CanTransferDirection::Tx)),
            (None, None) => None,
        }
    }

    fn stage(&mut self, start: f64) {
        while let Some((requested, direction)) = self.next_request()
            && requested <= start
        {
            let frame = match direction {
                CanTransferDirection::Rx => self.rx.pop_front(),
                CanTransferDirection::Tx => self.tx.pop_front(),
            }
            .expect("front from next_request");
            let id = frame.frame_id;
            // The first eleven identifier bits arbitrate first. A standard
            // data frame wins the SRR/IDE tie against an extended frame.
            let priority = match frame.format {
                CanFrameFormat::Standard => (id, false, 0),
                CanFrameFormat::Extended => (id >> 18, true, id & 0x3ffff),
            };
            self.ready
                .entry(priority)
                .or_default()
                .push_back(Request { frame, direction });
        }
    }

    fn advance(
        &mut self,
        horizon: f64,
        duration: f64,
        out: &mut Vec<Injection>,
        wire: &mut Vec<CanWireFrame>,
    ) {
        loop {
            if let Some(frame) = &self.in_flight {
                if frame.time_s > horizon {
                    break;
                }
                out.push(self.in_flight.take().expect("in flight"));
            }
            let mut start_s = self.free_at();
            if self.ready.is_empty() {
                let Some((time, _)) = self.next_request() else {
                    break;
                };
                start_s = start_s.max(time);
            }
            // Starting a new frame at exactly the current interpreter time
            // must wait until every script at that time has had a chance to TX.
            if start_s >= horizon {
                break;
            }
            if start_s > self.free_at() {
                self.burst_start = start_s;
                self.burst_bits = 0;
            }
            self.stage(start_s);
            let mut winner = self.ready.first_entry().expect("at least one due request");
            let Request {
                mut frame,
                direction,
            } = winner.get_mut().pop_front().expect("nonempty queue");
            if winner.get().is_empty() {
                winner.remove();
            }
            let bits = frame_bits(&frame);
            self.burst_bits += u64::from(bits);
            let end_s = self.free_at();
            wire.push(CanWireFrame {
                direction,
                bus: frame.bus,
                id: frame.frame_id,
                format: match frame.format {
                    CanFrameFormat::Standard => "standard",
                    CanFrameFormat::Extended => "extended",
                },
                bytes: frame.bytes.clone(),
                requested_s: frame.time_s,
                start_s,
                end_s,
                queued_s: start_s - frame.time_s,
                bits,
                completed: end_s <= duration,
            });
            if direction == CanTransferDirection::Rx && end_s < duration {
                frame.time_s = end_s;
                self.in_flight = Some(frame);
            }
        }
    }
}

/// Worst-case stuffing from SOF through the CRC sequence. Delimiters, ACK,
/// EOF and intermission use a further 13 bits outside the stuffed region.
fn frame_bits(frame: &Injection) -> u32 {
    let header = match frame.format {
        CanFrameFormat::Standard => 34,
        CanFrameFormat::Extended => 54,
    };
    let stuffable = header + 8 * frame.bytes.len() as u32;
    stuffable + (stuffable - 1) / 4 + 13
}
