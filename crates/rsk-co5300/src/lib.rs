// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 RS-Key contributors

//! CO5300AF-05 QSPI wire format for the Waveshare RP2350-Touch-AMOLED-1.8 V2
//! panel: geometry, window addressing and the PIO nibble packing the vendor
//! demo puts on the wire.
//!
//! The panel has no hardware QSPI on the RP2350, so the firmware drives it with
//! a TX-only PIO state machine on four data lines plus DMA. Everything here is
//! the byte-level half of that driver — the parts a host can test — while the
//! state machine, the DMA bands and the reset timings live in
//! `firmware/src/display_panel_co5300.rs`.
//!
//! This crate is deliberately pure (no `embassy` / HAL dependency) so the
//! packing is unit-testable on the host, mirroring `rsk-led`.

#![cfg_attr(not(test), no_std)]

/// Visible panel width in pixels (portrait).
pub const PANEL_W: u16 = 368;
/// Visible panel height in pixels (portrait).
pub const PANEL_H: u16 = 448;
/// The GRAM is 16 pixels wider than the visible area, so every X coordinate
/// the demo sends is shifted by this (the vendor `SetWindows` adds 16 to both
/// X edges).
pub const WINDOW_OFFSET_X: u16 = 16;

/// QSPI command: single-line register write (command + 3-byte address + data).
pub const CMD_REG_WRITE: u8 = 0x02;
/// QSPI command: quad-line write — arms the pixel stream after RAMWR.
pub const CMD_QUAD_WRITE: u8 = 0x32;
/// Column address set.
pub const REG_CASET: u8 = 0x2A;
/// Row address set.
pub const REG_RASET: u8 = 0x2B;
/// Memory write.
pub const REG_RAMWR: u8 = 0x2C;

/// CASET / RASET parameter bytes for a window rect, in the demo's addressing:
/// X edges shift by [`WINDOW_OFFSET_X`], the end edge is inclusive
/// (`x + w - 1`, `y + h - 1`), all four values big-endian per edge.
pub fn window_params(x: u16, y: u16, w: u16, h: u16) -> ([u8; 4], [u8; 4]) {
    let xs = u32::from(x) + u32::from(WINDOW_OFFSET_X);
    let xe = u32::from(x) + u32::from(w) + u32::from(WINDOW_OFFSET_X) - 1;
    let ys = u32::from(y);
    let ye = u32::from(y) + u32::from(h) - 1;
    (
        [
            (xs >> 8) as u8,
            (xs & 0xFF) as u8,
            (xe >> 8) as u8,
            (xe & 0xFF) as u8,
        ],
        [
            (ys >> 8) as u8,
            (ys & 0xFF) as u8,
            (ye >> 8) as u8,
            (ye & 0xFF) as u8,
        ],
    )
}

/// The 3-byte address field the demo sends with every register write:
/// `0x00`, the register, `0x00`.
pub fn reg_addr_triple(reg: u8) -> [u8; 3] {
    [0x00, reg, 0x00]
}

/// The demo's nibble packing: one byte becomes the four 32-bit words the PIO
/// state machine consumes, most-significant bit pair first. Each word carries
/// two bits of the byte — `bit 2i` in bit 24, `bit 2i+1` in bit 28 — so the
/// first `out pins, 4` of a word puts `bit 2i+1` on the base data line and the
/// next puts `bit 2i`, eight quad-clocks per byte with the data lines idle
/// between pairs. This is the vendor `QSPI_DATA_Write` / `QSPI_CMD_Write`
/// packing verbatim; the firmware pushes the words in array order.
pub fn pack_nibbles(val: u8) -> [u32; 4] {
    let mut buf = [0u8; 4];
    for i in 0..4 {
        let bit1 = (val >> (2 * i)) & 1;
        let bit2 = (val >> (2 * i + 1)) & 1;
        buf[3 - i] = bit1 | (bit2 << 4);
    }
    [
        u32::from(buf[0]) << 24,
        u32::from(buf[1]) << 24,
        u32::from(buf[2]) << 24,
        u32::from(buf[3]) << 24,
    ]
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
