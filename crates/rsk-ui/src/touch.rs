// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 RS-Key contributors

//! Parsing a capacitive-touch report into a panel coordinate. The controller in
//! the field: CST820 on the Waveshare AMOLED-1.8. Pure and host-tested: the
//! firmware's `display.rs` does the I2C transfer (read the report block and hand
//! the raw bytes here), so the bit-twiddling that turns a report into the point
//! [`crate::hit_confirm`] will judge sits under test rather than buried in the
//! driver — a wrong reconstruction maps a tap to the wrong button.

use crate::Point;

/// Parse a CST820 report block read starting at register `0x01` — the touch
/// controller on the Waveshare RP2350-Touch-AMOLED-1.8. Returns the first
/// finger's coordinate, or `None`.
///
/// Byte layout as read (six bytes): `[1]` low nibble is the number of points,
/// `[2]` X high 4 bits in the low nibble | `[3]` X low 8 bits, `[4]` Y high 4
/// bits in the low nibble | `[5]` Y low 8 bits. Both axes are 12-bit and
/// already in the panel's own axes — no rotation or flip step follows.
pub fn parse_cst820(report: &[u8]) -> Option<Point> {
    if report.len() < 6 || report[1] & 0x0F == 0 {
        return None;
    }
    let x = (((report[2] & 0x0F) as u16) << 8) | report[3] as u16;
    let y = (((report[4] & 0x0F) as u16) << 8) | report[5] as u16;
    Some(Point::new(x, y))
}

#[cfg(test)]
#[path = "touch_tests.rs"]
mod tests;
