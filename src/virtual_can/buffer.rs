// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-handle receive queues. Arrival order and queue pressure are independent
//! of the script's polling cadence. The eviction policy is a simulator choice.

use super::{
    Injection, RxConfig, bit_mask, bit_offset_arg, can_call_error, id_arg, integer_arg,
    integer_bit_width, numeric_u32_arg, raw_wire_position, read_raw_field, validate_raw_field,
};
use crate::{CanBufferStats, EvalError, HardwareCall};
use std::collections::VecDeque;

/// Both buffered constructors in the pinned CanComms catalogue specify 32.
const CAPACITY: usize = 32;

#[derive(Debug, Clone)]
pub(super) struct ReceiveBuffer {
    frames: VecDeque<Injection>,
    pub stats: CanBufferStats,
}

impl ReceiveBuffer {
    pub fn new(handle: u32, bus: i32) -> Self {
        Self {
            frames: VecDeque::with_capacity(CAPACITY),
            stats: CanBufferStats {
                handle,
                bus,
                capacity: CAPACITY,
                ..Default::default()
            },
        }
    }

    pub fn fill(
        &mut self,
        injections: &[Injection],
        cursor: &mut usize,
        config: &RxConfig,
        now: f64,
    ) {
        while let Some(frame) = injections.get(*cursor)
            && frame.time_s <= now
        {
            *cursor += 1;
            if !config.accepts(frame) {
                continue;
            }
            self.stats.received += 1;
            if self.frames.len() == CAPACITY {
                self.frames.pop_front();
                self.stats.dropped += 1;
                self.stats.first_overflow_s.get_or_insert(frame.time_s);
            }
            self.frames.push_back(frame.clone());
            self.stats.depth = self.frames.len();
            self.stats.peak_depth = self.stats.peak_depth.max(self.stats.depth);
        }
    }

    pub fn take(
        &mut self,
        call: &HardwareCall,
        config: &RxConfig,
    ) -> Result<Option<Injection>, EvalError> {
        let index = if call.method == "RxFindMessage" {
            let id = id_arg(call, 1, config.format, "id")?;
            let filter = FieldFilter::parse(call, config.big_endian)?;
            let mut found = None;
            for (index, frame) in self.frames.iter().enumerate() {
                if id != 0 && frame.frame_id != id {
                    continue;
                }
                if let Some(filter) = &filter
                    && !filter.matches(frame, call)?
                {
                    continue;
                }
                found = Some(index);
                break;
            }
            let Some(index) = found else {
                return Ok(None);
            };
            index
        } else {
            0
        };
        let frame = self.frames.remove(index);
        if frame.is_some() {
            self.stats.consumed += 1;
            self.stats.depth = self.frames.len();
        }
        Ok(frame)
    }
}

struct FieldFilter {
    big_endian: bool,
    offset: u16,
    width: u16,
    value: u32,
}

impl FieldFilter {
    fn parse(call: &HardwareCall, big_endian: bool) -> Result<Option<Self>, EvalError> {
        if integer_arg(call, 3)? == 0 {
            return Ok(None);
        }
        let offset = bit_offset_arg(call, 2)?;
        let width = integer_bit_width(call, 3)?;
        validate_raw_field(8, offset, width, big_endian, call)?;
        let value = numeric_u32_arg(call, 4)?;
        if u64::from(value) > bit_mask(width) {
            return Err(can_call_error(
                call,
                format!("match value {value} does not fit in {width} bits"),
            ));
        }
        Ok(Some(Self {
            big_endian,
            offset,
            width,
            value,
        }))
    }

    fn matches(&self, frame: &Injection, call: &HardwareCall) -> Result<bool, EvalError> {
        // A shorter frame can never match. Preserve it for an independent
        // search or FIFO read, and continue searching the rest of the queue.
        for bit in [self.offset, self.offset + self.width - 1] {
            if raw_wire_position(bit, self.big_endian).0 >= frame.bytes.len() {
                return Ok(false);
            }
        }
        Ok(
            read_raw_field(&frame.bytes, self.offset, self.width, self.big_endian, call)?
                == u64::from(self.value),
        )
    }
}
