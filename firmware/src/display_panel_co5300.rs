// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 RS-Key contributors

//! CO5300 QSPI transport for the Waveshare RP2350-Touch-AMOLED-1.8 V2 panel.
//!
//! The RP2350 has no hardware QSPI controller, so the panel is driven the way
//! the vendor demo drives it: one TX-only PIO state machine on four data lines
//! (GPIO 11-14) with SCLK as the side-set pin (GPIO 10), plus DMA for the pixel
//! stream. Commands, addresses and the RAMWR arming word go through the FIFO as
//! packed nibble words; pixels go through DMA as raw RGB565 bytes. The wire
//! format lives in [`rsk_co5300`]; this file is the state machine, the reset
//! timings and the damage-driven band transfer.

use core::convert::Infallible;

use embassy_futures::{block_on, poll_once};
use embassy_rp::dma::{Channel, ChannelInstance};
use embassy_rp::gpio::{Level, Output};
use embassy_rp::interrupt::typelevel::Binding;
use embassy_rp::peripherals::{DMA_CH0, PIO0};
use embassy_rp::pio::{
    Common, Config as PioConfig, Direction, FifoJoin, LoadedProgram, PioPin, ShiftDirection,
    StateMachine,
};
use embassy_rp::{Peri, dma};
use embassy_time::{Duration, block_for};
use embedded_graphics::{
    Pixel,
    draw_target::DrawTarget,
    geometry::{OriginDimensions, Point as EgPoint, Size},
    pixelcolor::{IntoStorage, Rgb565},
    primitives::Rectangle,
};

const DIRECT_CHUNK_BYTES: usize = rsk_ui::PANEL_W as usize * 2;
const SOLID_CHUNK_BYTES: usize = DIRECT_CHUNK_BYTES * 2;

/// Zero hold for [`Panel::register_write`]: the transaction still flushes and
/// CS still toggles, there is simply no wait between them. embassy-time's
/// `Duration` has no `ZERO` constant.
const NO_HOLD: Duration = Duration::from_ticks(0);

/// TX-only 4-wire QSPI PIO transport. The vendor program shifts one nibble per
/// SCLK period: `out pins, 4` drives the four data lines with SCLK low, `nop
/// side 1` raises SCLK. Two instructions per nibble at divider 1, so the wire
/// rate is clk_sys/2 — the ratio `BUILD_DISPLAY_SYS_CLOCK_HZ`'s const assert
/// enforces.
pub(crate) struct QspiDisplayTx {
    sm: StateMachine<'static, PIO0, 0>,
    dma: Channel<'static>,
    _program: LoadedProgram<'static, PIO0>,
}

impl QspiDisplayTx {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        common: &mut Common<'static, PIO0>,
        mut sm: StateMachine<'static, PIO0, 0>,
        sclk: Peri<'static, impl PioPin>,
        dio0: Peri<'static, impl PioPin>,
        dio1: Peri<'static, impl PioPin>,
        dio2: Peri<'static, impl PioPin>,
        dio3: Peri<'static, impl PioPin>,
        dma: Peri<'static, DMA_CH0>,
        irq: impl Binding<<DMA_CH0 as ChannelInstance>::Interrupt, dma::InterruptHandler<DMA_CH0>>
        + 'static,
        frequency: u32,
    ) -> Self {
        // The vendor 4-wire program, verbatim: one nibble out per SCLK period,
        // SCLK as the side-set pin. `opt` lets the assembler fold delay slots;
        // it does not change the waveform.
        let program = embassy_rp::pio::program::pio_asm!(
            ".side_set 1 opt",
            ".wrap_target",
            "out pins, 4 side 0",
            "nop side 1",
            ".wrap",
        );
        let program = common.load_program(&program.program);
        let mut sclk = common.make_pio_pin(sclk);
        let dio0 = common.make_pio_pin(dio0);
        let dio1 = common.make_pio_pin(dio1);
        let dio2 = common.make_pio_pin(dio2);
        let dio3 = common.make_pio_pin(dio3);
        sclk.set_output_inversion(false);

        let mut config = PioConfig::default();
        config.use_program(&program, &[&sclk]);
        config.set_out_pins(&[&dio0, &dio1, &dio2, &dio3]);
        config.shift_out.auto_fill = true;
        config.shift_out.direction = ShiftDirection::Left;
        config.shift_out.threshold = 8;
        config.fifo_join = FifoJoin::TxOnly;
        // One nibble per two instructions at divider 1, so the wire rate is
        // clk_sys/2. `BUILD_DISPLAY_SYS_CLOCK_HZ`'s const assert already refuses
        // a board file that breaks the ratio; this is the backstop for a second
        // caller.
        assert_eq!(
            embassy_rp::clocks::clk_sys_freq(),
            frequency * 2,
            "the display PIO clocks at half clk_sys and sets no divider"
        );
        config.clock_divider = 1u8.into();
        sm.set_config(&config);
        sm.set_pins(Level::Low, &[&sclk, &dio0, &dio1, &dio2, &dio3]);
        sm.set_pin_dirs(Direction::Out, &[&sclk, &dio0, &dio1, &dio2, &dio3]);
        sm.set_enable(true);

        Self {
            sm,
            dma: Channel::new(dma, irq),
            _program: program,
        }
    }

    /// Push one byte as the four packed nibble words the state machine
    /// consumes (most-significant bit pair first), waiting for FIFO room. The
    /// vendor `QSPI_DATA_Write` / `QSPI_CMD_Write` packing, via [`rsk_co5300`].
    fn blocking_write_byte(&mut self, byte: u8) {
        for value in rsk_co5300::pack_nibbles(byte) {
            while !self.sm.tx().try_push(value) {}
            // Clear an earlier empty-FIFO latch so a later flush observes it.
            self.sm.tx().stalled();
        }
    }

    fn blocking_write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.blocking_write_byte(byte);
        }
        self.flush();
    }

    async fn write(&mut self, bytes: &[u8]) {
        // A gap between DMA bands can latch a stall before the final band.
        self.sm.tx().stalled();
        let mut dma = self.dma.reborrow();
        self.sm.tx().dma_push(&mut dma, bytes, false).await;
    }

    fn flush(&mut self) {
        while !self.sm.tx().empty() {}
        while !self.sm.tx().stalled() {}
    }
}

/// The write-only panel after initialization. Complete frames use retained
/// commands and two DMA bands; small animations use the raw direct path. The
/// scene is the 240×320 UI surface; [`rsk_co5300::window_params`] maps it onto
/// the panel's wider GRAM (X shifted by 16).
pub(crate) struct Panel {
    qspi: QspiDisplayTx,
    cs: Output<'static>,
    // Keep the panel out of reset. Dropping an embassy GPIO output disconnects it.
    _rst: Output<'static>,
    // The AMOLED power rail (DSI_PWR_EN), held high for the device's lifetime.
    // Held so dropping it does not disconnect the pad (funcsel = Null on drop).
    _dsi_pwr: Output<'static>,
    damage_key: rsk_ui::scene::DamageKey,
    tile_tags: [rsk_ui::scene::DamageTag; rsk_ui::scene::DAMAGE_TILES],
    tags_valid: bool,
}

impl OriginDimensions for Panel {
    fn size(&self) -> Size {
        Size::new(rsk_ui::PANEL_W.into(), rsk_ui::PANEL_H.into())
    }
}

impl Panel {
    pub(crate) fn new(
        qspi: QspiDisplayTx,
        cs: Output<'static>,
        rst: Output<'static>,
        dsi_pwr: Output<'static>,
        damage_key: rsk_ui::scene::DamageKey,
    ) -> Self {
        let mut panel = Self {
            qspi,
            cs,
            _rst: rst,
            _dsi_pwr: dsi_pwr,
            damage_key,
            tile_tags: [0; rsk_ui::scene::DAMAGE_TILES],
            tags_valid: false,
        };
        panel.reset_and_init();
        panel
    }

    /// One QSPI register transaction: command `0x02`, the 3-byte address field,
    /// then the parameter bytes, all nibble-packed. `hold` keeps CS asserted
    /// afterwards for the panel's timing (Sleep Out, display-on).
    fn register_write(&mut self, reg: u8, params: &[u8], hold: Duration) {
        self.cs.set_low();
        self.qspi.blocking_write_byte(rsk_co5300::CMD_REG_WRITE);
        for &b in &rsk_co5300::reg_addr_triple(reg) {
            self.qspi.blocking_write_byte(b);
        }
        self.qspi.blocking_write(params);
        self.qspi.flush();
        block_for(hold);
        self.cs.set_high();
    }

    /// Hardware reset and the vendor init sequence, verbatim from
    /// `AMOLED_1IN8_InitReg`. No `0x21` (inversion on) — the panel ships
    /// non-inverted, matching the demo.
    fn reset_and_init(&mut self) {
        self._rst.set_high();
        block_for(Duration::from_millis(50));
        self._rst.set_low();
        block_for(Duration::from_millis(50));
        self._rst.set_high();
        block_for(Duration::from_millis(300));

        self.register_write(0x11, &[], Duration::from_millis(120)); // Sleep Out
        self.register_write(0xC4, &[0x80], NO_HOLD);
        self.register_write(0x44, &[0x01, 0xD7], NO_HOLD);
        self.register_write(0x35, &[0x00], NO_HOLD);
        self.register_write(0x53, &[0x20], Duration::from_millis(10));
        self.register_write(0x29, &[], Duration::from_millis(10)); // Display On
        self.register_write(0x51, &[0xA0], NO_HOLD); // brightness
        self.register_write(0x20, &[], NO_HOLD); // inversion off
        self.register_write(0x36, &[0x00], NO_HOLD); // MADCTL: RGB, portrait
        self.register_write(0x3A, &[0x05], NO_HOLD); // RGB565
    }

    /// CASET / RASET / RAMWR, each its own transaction (the demo toggles CS per
    /// register). X edges shift by [`rsk_co5300::WINDOW_OFFSET_X`].
    fn begin_window(&mut self, rect: rsk_ui::Rect) {
        let (caset, raset) = rsk_co5300::window_params(rect.x, rect.y, rect.w, rect.h);
        self.register_write(rsk_co5300::REG_CASET, &caset, NO_HOLD);
        self.register_write(rsk_co5300::REG_RASET, &raset, NO_HOLD);
        self.register_write(rsk_co5300::REG_RAMWR, &[], NO_HOLD);
    }

    /// Arm the pixel stream and hold CS low: command `0x32` then the RAMWR
    /// address words, the demo's `QSPI_Pixel_Write(0x2c)`. The header is pushed
    /// but not flushed — the DMA bands that follow drain the FIFO in order.
    fn open_pixel_stream(&mut self) {
        self.cs.set_low();
        for &b in &[
            rsk_co5300::CMD_QUAD_WRITE,
            0x00,
            rsk_co5300::REG_RAMWR,
            0x00,
        ] {
            self.qspi.blocking_write_byte(b);
        }
    }

    fn close_pixel_stream(&mut self) {
        self.qspi.flush();
        self.cs.set_high();
    }

    fn present_rect(&mut self, scene: &rsk_ui::scene::Scene, rect: rsk_ui::Rect) {
        let mut band_a = [0; rsk_ui::scene::BAND_BYTES];
        let mut band_b = [0; rsk_ui::scene::BAND_BYTES];
        let max_band_height = rsk_ui::scene::dma_band_height(rect.w);
        let mut height_a = max_band_height.min(rect.h);
        scene.raster_band(rect, rect.y, height_a, &mut band_a);
        self.begin_window(rect);
        self.open_pixel_stream();
        let mut y = rect.y + height_a;

        loop {
            let len_a = usize::from(rect.w) * usize::from(height_a) * 2;
            let has_b = y < rect.y + rect.h;
            let height_b;
            {
                let future = self.qspi.write(&band_a[..len_a]);
                let mut transfer = core::pin::pin!(future);
                let first = poll_once(transfer.as_mut());
                height_b = if has_b {
                    let height = max_band_height.min(rect.y + rect.h - y);
                    scene.raster_band(rect, y, height, &mut band_b);
                    height
                } else {
                    0
                };
                match first {
                    core::task::Poll::Ready(()) => {}
                    core::task::Poll::Pending => block_on(transfer.as_mut()),
                }
            }
            if !has_b {
                break;
            }
            y += height_b;

            let len_b = usize::from(rect.w) * usize::from(height_b) * 2;
            let has_a = y < rect.y + rect.h;
            let next_height_a;
            {
                let future = self.qspi.write(&band_b[..len_b]);
                let mut transfer = core::pin::pin!(future);
                let first = poll_once(transfer.as_mut());
                next_height_a = if has_a {
                    let height = max_band_height.min(rect.y + rect.h - y);
                    scene.raster_band(rect, y, height, &mut band_a);
                    height
                } else {
                    0
                };
                match first {
                    core::task::Poll::Ready(()) => {}
                    core::task::Poll::Pending => block_on(transfer.as_mut()),
                }
            }
            if !has_a {
                break;
            }
            height_a = next_height_a;
            y += height_a;
        }

        self.close_pixel_stream();
    }
}

impl rsk_ui::scene::FrameTarget for Panel {
    fn damage_key(&self) -> rsk_ui::scene::DamageKey {
        self.damage_key
    }

    fn present_scene(&mut self, scene: &rsk_ui::scene::Scene) -> bool {
        let previous_valid = self.tags_valid;
        self.tags_valid = false;
        let mut next_tags = [0; rsk_ui::scene::DAMAGE_TILES];
        let mut rects = [rsk_ui::Rect::new(0, 0, 0, 0); rsk_ui::scene::DAMAGE_TILES];
        let len = scene.damage_rects(&self.tile_tags, previous_valid, &mut next_tags, &mut rects);
        for rect in &rects[..len] {
            self.present_rect(scene, *rect);
        }
        self.tile_tags = next_tags;
        self.tags_valid = true;
        true
    }

    fn present_damage(&mut self, scene: &rsk_ui::scene::Scene, rects: &[rsk_ui::Rect]) -> bool {
        self.tags_valid = false;
        for rect in rects {
            self.present_rect(scene, *rect);
        }
        true
    }
}

impl DrawTarget for Panel {
    type Color = Rgb565;
    type Error = Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
        &mut self,
        pixels: I,
    ) -> Result<(), Self::Error> {
        self.tags_valid = false;
        let mut row = [0; DIRECT_CHUNK_BYTES];
        let mut start = EgPoint::zero();
        let mut previous = EgPoint::new(-2, -2);
        let mut used = 0;
        for Pixel(point, color) in pixels {
            if point.x < 0
                || point.y < 0
                || point.x >= i32::from(rsk_ui::PANEL_W)
                || point.y >= i32::from(rsk_ui::PANEL_H)
            {
                continue;
            }
            if used != 0 && (point.y != previous.y || point.x != previous.x + 1) {
                let rect = rsk_ui::Rect::new(start.x as u16, start.y as u16, used as u16 / 2, 1);
                self.begin_window(rect);
                self.open_pixel_stream();
                block_on(self.qspi.write(&row[..used]));
                self.close_pixel_stream();
                used = 0;
            }
            if used == 0 {
                start = point;
            }
            let bytes = color.into_storage().to_be_bytes();
            row[used] = bytes[0];
            row[used + 1] = bytes[1];
            used += 2;
            previous = point;
        }
        if used != 0 {
            let rect = rsk_ui::Rect::new(start.x as u16, start.y as u16, used as u16 / 2, 1);
            self.begin_window(rect);
            self.open_pixel_stream();
            block_on(self.qspi.write(&row[..used]));
            self.close_pixel_stream();
        }
        Ok(())
    }

    fn fill_contiguous<I: IntoIterator<Item = Rgb565>>(
        &mut self,
        area: &Rectangle,
        colors: I,
    ) -> Result<(), Self::Error> {
        self.tags_valid = false;
        let left = area.top_left.x.max(0).min(i32::from(rsk_ui::PANEL_W));
        let top = area.top_left.y.max(0).min(i32::from(rsk_ui::PANEL_H));
        let right = (area.top_left.x + area.size.width as i32)
            .max(0)
            .min(i32::from(rsk_ui::PANEL_W));
        let bottom = (area.top_left.y + area.size.height as i32)
            .max(0)
            .min(i32::from(rsk_ui::PANEL_H));
        if left >= right || top >= bottom {
            return Ok(());
        }
        let rect = rsk_ui::Rect::new(
            left as u16,
            top as u16,
            (right - left) as u16,
            (bottom - top) as u16,
        );
        let mut source = colors.into_iter();
        let mut ox = 0;
        let mut oy = 0;
        let mut source_done = false;
        let mut fill = |buffer: &mut [u8]| {
            let mut used = 0;
            while !source_done && oy < area.size.height && used + 2 <= buffer.len() {
                let Some(color) = source.next() else {
                    source_done = true;
                    break;
                };
                let x = area.top_left.x + ox as i32;
                let y = area.top_left.y + oy as i32;
                ox += 1;
                if ox == area.size.width {
                    ox = 0;
                    oy += 1;
                }
                if x < left || x >= right || y < top || y >= bottom {
                    continue;
                }
                let bytes = color.into_storage().to_be_bytes();
                buffer[used] = bytes[0];
                buffer[used + 1] = bytes[1];
                used += 2;
            }
            (used, source_done || oy == area.size.height)
        };

        let mut chunk_a = [0; DIRECT_CHUNK_BYTES];
        let (mut len_a, first_done) = fill(&mut chunk_a);
        if len_a == 0 {
            return Ok(());
        }
        self.begin_window(rect);
        self.open_pixel_stream();
        if first_done {
            block_on(self.qspi.write(&chunk_a[..len_a]));
            self.close_pixel_stream();
            return Ok(());
        }
        let mut chunk_b = [0; DIRECT_CHUNK_BYTES];
        loop {
            let (len_b, done_b);
            {
                let future = self.qspi.write(&chunk_a[..len_a]);
                let mut transfer = core::pin::pin!(future);
                let first = poll_once(transfer.as_mut());
                (len_b, done_b) = fill(&mut chunk_b);
                match first {
                    core::task::Poll::Ready(()) => {}
                    core::task::Poll::Pending => block_on(transfer.as_mut()),
                }
            }
            if len_b == 0 {
                break;
            }
            if done_b {
                block_on(self.qspi.write(&chunk_b[..len_b]));
                break;
            }

            let (next_len_a, done_a);
            {
                let future = self.qspi.write(&chunk_b[..len_b]);
                let mut transfer = core::pin::pin!(future);
                let first = poll_once(transfer.as_mut());
                (next_len_a, done_a) = fill(&mut chunk_a);
                match first {
                    core::task::Poll::Ready(()) => {}
                    core::task::Poll::Pending => block_on(transfer.as_mut()),
                }
            }
            if next_len_a == 0 {
                break;
            }
            if done_a {
                block_on(self.qspi.write(&chunk_a[..next_len_a]));
                break;
            }
            len_a = next_len_a;
        }
        self.close_pixel_stream();
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        self.tags_valid = false;
        let left = area.top_left.x.max(0).min(i32::from(rsk_ui::PANEL_W));
        let top = area.top_left.y.max(0).min(i32::from(rsk_ui::PANEL_H));
        let right = (area.top_left.x + area.size.width as i32)
            .max(0)
            .min(i32::from(rsk_ui::PANEL_W));
        let bottom = (area.top_left.y + area.size.height as i32)
            .max(0)
            .min(i32::from(rsk_ui::PANEL_H));
        if left >= right || top >= bottom {
            return Ok(());
        }
        let rect = rsk_ui::Rect::new(
            left as u16,
            top as u16,
            (right - left) as u16,
            (bottom - top) as u16,
        );
        let bytes = color.into_storage().to_be_bytes();
        let mut chunk = [0; SOLID_CHUNK_BYTES];
        for pixel in chunk.as_chunks_mut::<2>().0 {
            pixel.copy_from_slice(&bytes);
        }
        self.begin_window(rect);
        self.open_pixel_stream();
        let mut remaining = usize::from(rect.w) * usize::from(rect.h) * 2;
        while remaining != 0 {
            let len = remaining.min(chunk.len());
            block_on(self.qspi.write(&chunk[..len]));
            remaining -= len;
        }
        self.close_pixel_stream();
        Ok(())
    }
}
