// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 RS-Key contributors

//! The blocking I2C1 driver subset and the board's CST820 touch reports.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rp2350_emu::{MmioCtx, MmioDevice};

use super::Regs;

pub const I2C1_BASE: u32 = 0x4009_8000;
/// 7-bit I2C address of the CST820 on the Waveshare RP2350-Touch-AMOLED-1.8.
const CST820: u32 = 0x15;
/// The one register the firmware reads: the touch report block.
const CST820_REG: [u8; 1] = [0x01];
const CST820_LEN: usize = 6;
/// Longest write the controller sees: the two-byte bring-up register writes.
const ADDR_LIMIT: usize = 2;
/// Panel pixel bounds the CST820 reports in (physical 368x448 AMOLED).
pub const WIDTH: usize = 368;
pub const HEIGHT: usize = 448;
const TARGET: u32 = 0x04;
const DATA_CMD: u32 = 0x10;
const INTR_STAT: u32 = 0x2C;
const INTR_MASK: u32 = 0x30;
const RAW_INTR_STAT: u32 = 0x34;
const RX_TL: u32 = 0x38;
const CLR_INTR: u32 = 0x40;
const CLR_RX_UNDER: u32 = 0x44;
const CLR_RX_OVER: u32 = 0x48;
const CLR_TX_ABRT: u32 = 0x54;
const CLR_STOP_DET: u32 = 0x60;
const ENABLE: u32 = 0x6C;
const STATUS: u32 = 0x70;
const TXFLR: u32 = 0x74;
const RXFLR: u32 = 0x78;
const TX_ABRT_SOURCE: u32 = 0x80;
const ENABLE_STATUS: u32 = 0x9C;
const FIFO_DEPTH: usize = 16;
const IRQ: u32 = 37;
/// tp_rst (GPIO5) on the AMOLED board; the controller is held reset while low.
const TOUCH_RESET: u64 = 1 << 5;
const READ: u32 = 1 << 8;
const STOP: u32 = 1 << 9;
const RX_UNDER: u32 = 1;
const RX_OVER: u32 = 1 << 1;
const TX_ABORT: u32 = 1 << 6;
const STOP_DET: u32 = 1 << 9;
const TX_EMPTY: u32 = 1 << 4;
const RX_FULL: u32 = 1 << 2;

#[derive(Default)]
pub struct Touch {
    pub pad: Option<super::taps::Pad>,
    pub point: Option<(u16, u16)>,
    pub until_ns: u64,
    pub now_ns: u64,
    pub reports: u64,
    pub reset: bool,
}

impl Touch {
    pub fn sample(&mut self, pins: u64) {
        self.reset = pins & TOUCH_RESET == 0;
    }

    /// A CST820 has no ack or latch: every read of register `0x01` samples the
    /// finger state afresh, so the report is rebuilt per read rather than held.
    fn report(&mut self) -> Option<(u16, u16)> {
        if self.reset {
            return None;
        }
        self.reports += 1;
        if let Some(pad) = &mut self.pad {
            pad.read(self.now_ns)
                .filter(|p| {
                    usize::from(p.x) < WIDTH && usize::from(p.y) < HEIGHT
                })
                .map(|p| (p.x, p.y))
        } else if self.now_ns < self.until_ns {
            self.point
        } else {
            None
        }
    }

    pub fn reboot(&mut self, now: u64) {
        self.until_ns = self.until_ns.saturating_sub(now);
        self.now_ns = 0;
        self.reset = true;
        if let Some(pad) = &mut self.pad {
            pad.reboot(now);
        }
    }
}

/// Six bytes as [`rsk_ui::touch::parse_cst820`] reads them: `[1]` low nibble is
/// the point count, `[2]`/`[3]` the 12-bit X, `[4]`/`[5]` the 12-bit Y.
fn encode_report(point: Option<(u16, u16)>) -> [u8; CST820_LEN] {
    let Some((x, y)) = point else {
        return [0; CST820_LEN];
    };
    [
        0,
        1,
        ((x >> 8) & 0x0F) as u8,
        (x & 0xFF) as u8,
        ((y >> 8) & 0x0F) as u8,
        (y & 0xFF) as u8,
    ]
}

pub type SharedTouch = Arc<Mutex<Touch>>;

pub struct I2c {
    pub touch: SharedTouch,
    regs: Regs,
    rx: VecDeque<u8>,
    address: Vec<u8>,
    report: [u8; CST820_LEN],
    index: usize,
    ended: bool,
    raw: u32,
}

impl I2c {
    pub fn new(touch: SharedTouch) -> Self {
        Self {
            touch,
            regs: Regs::default(),
            rx: VecDeque::new(),
            address: Vec::new(),
            report: [0; CST820_LEN],
            index: 0,
            ended: true,
            raw: 0,
        }
    }

    fn command(&mut self, word: u32) {
        if self.regs.read(ENABLE) & 1 == 0 {
            return;
        }
        if self.regs.read(TARGET) != CST820 {
            self.raw |= TX_ABORT | STOP_DET;
            return;
        }
        if self.touch.lock().unwrap().reset {
            self.raw |= TX_ABORT | STOP_DET;
            return;
        }
        if word & READ != 0 {
            if self.address.as_slice() != CST820_REG.as_slice() || self.index >= CST820_LEN {
                self.raw |= TX_ABORT | STOP_DET;
                return;
            }
            if self.index == 0 {
                self.report = encode_report(self.touch.lock().unwrap().report());
            }
            if self.rx.len() < FIFO_DEPTH {
                self.rx.push_back(self.report[self.index]);
            } else {
                self.raw |= RX_OVER;
            }
            self.index += 1;
        } else {
            if self.ended {
                self.address.clear();
                self.index = 0;
            }
            if self.address.len() == ADDR_LIMIT {
                self.raw |= TX_ABORT | STOP_DET;
                return;
            }
            self.address.push(word as u8);
        }
        self.ended = word & STOP != 0;
        if self.ended {
            self.raw |= STOP_DET;
        }
    }

    fn raw(&self) -> u32 {
        self.raw
            | if self.regs.read(ENABLE) & 1 != 0 {
                TX_EMPTY
            } else {
                0
            }
            | if self.rx.len() as u32 > self.regs.read(RX_TL) {
                RX_FULL
            } else {
                0
            }
    }

    fn irq(&self, ctx: &mut MmioCtx) {
        if self.raw() & self.regs.read(INTR_MASK) != 0 {
            ctx.raise_irqs |= 1 << IRQ;
        }
    }
}

impl MmioDevice for I2c {
    fn read(&mut self, offset: u32, _size: u8, _ctx: &mut MmioCtx) -> u32 {
        match offset {
            DATA_CMD => match self.rx.pop_front() {
                Some(byte) => u32::from(byte),
                None => {
                    self.raw |= RX_UNDER;
                    0
                }
            },
            INTR_STAT => self.raw() & self.regs.read(INTR_MASK),
            RAW_INTR_STAT => self.raw(),
            CLR_INTR => {
                self.raw = 0;
                0
            }
            CLR_RX_UNDER | CLR_RX_OVER | CLR_TX_ABRT | CLR_STOP_DET => {
                self.raw &= !match offset {
                    CLR_RX_UNDER => RX_UNDER,
                    CLR_RX_OVER => RX_OVER,
                    CLR_TX_ABRT => TX_ABORT,
                    _ => STOP_DET,
                };
                0
            }
            STATUS => 6 | if self.rx.is_empty() { 0 } else { 8 },
            TXFLR => 0,
            RXFLR => self.rx.len() as u32,
            TX_ABRT_SOURCE => u32::from(self.raw & TX_ABORT != 0),
            ENABLE_STATUS => self.regs.read(ENABLE) & 1,
            _ => self.regs.read(offset),
        }
    }

    fn write(&mut self, offset: u32, value: u32, _size: u8, alias: u32, ctx: &mut MmioCtx) {
        if offset == DATA_CMD {
            self.command(value);
        } else {
            self.regs.write(offset, value, alias);
            if offset == ENABLE && self.regs.read(ENABLE) & 1 == 0 {
                self.rx.clear();
                self.ended = true;
            }
        }
        self.irq(ctx);
    }

    fn tick(&mut self, _sys_clks: u32, ctx: &mut MmioCtx) {
        self.irq(ctx);
    }
}

#[cfg(test)]
#[path = "touch_tests.rs"]
mod tests;