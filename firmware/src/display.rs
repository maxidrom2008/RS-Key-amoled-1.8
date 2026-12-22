// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 RS-Key contributors

//! This board's trusted display: the Waveshare RP2350-Touch-AMOLED-1.8 (CO5300
//! over QSPI, CST820 touch over I2C1), plus the board verbs the flow asks for.
//!
//! The flow itself — which screen is shown when, the PIN pad, the Approve/Deny
//! wait — is [`rsk_display`], where a host can run it against a window. What is
//! here is the part that is genuinely this board's: bringing the panel and the
//! touch controller up, and the [`rsk_display::Hooks`] impl wiring the wake
//! button and the firmware's own globals back in. The AMOLED has no backlight,
//! so `set_backlight` stays the trait's no-op; the panel's power rail
//! (`DSI_PWR_EN`) is driven high at bring-up and held.

use core::cell::RefCell;

use embassy_rp::gpio::{Input, Output};
use embassy_rp::i2c::{Blocking as I2cBlocking, I2c};
use embassy_rp::peripherals::I2C1;
use embassy_time::{Duration, Instant, block_for};

extern crate alloc;
use alloc::boxed::Box;

use rsk_display::TouchPad;
use rsk_rsa::RsaKey;

use crate::flash_storage::FlashStorage;
use crate::handler::FidoRng;

#[path = "display_panel_co5300.rs"]
mod display_panel;
use display_panel::Panel;
pub(crate) use display_panel::QspiDisplayTx;

pub use rsk_display::{DeviceInfo, DeviceKeys, UI_YIELD_FLOOR_MS, piv_ref_title};

/// CST820 7-bit I2C address — the touch controller on the Waveshare
/// RP2350-Touch-AMOLED-1.8.
const CST820_ADDR: u16 = 0x15;

/// CST820 bring-up: settle after the reset tail, then each init register retries
/// until it ACKs — a missed ACK at reset leaves touch dead for the session.
const TOUCH_INIT_SETTLE_MS: u64 = 100;
const TOUCH_INIT_ATTEMPTS: u8 = 5;
const TOUCH_INIT_RETRY_MS: u64 = 20;
/// Consecutive read NACKs that trigger one bounded re-init (self-heal), so a
/// lost bring-up recovers instead of reading "no touch" forever.
const TOUCH_NACK_HEAL_RUN: u8 = 20;
const TOUCH_REINIT_COOLDOWN_MS: u64 = 2000;

/// This board's instance of the flow.
pub type Ui = rsk_display::Ui<'static, Panel, Touch, DisplayHooks>;
/// The on-screen presence backend over this board's panel.
pub type TouchPresence = rsk_display::TouchPresence<'static, Panel, Touch, DisplayHooks>;
/// The cells this board's own screens borrow, handed to `build` and `status_task` only.
pub type Parked = rsk_display::Parked<'static, FlashStorage, FidoRng>;

/// The CO5300 panel's QSPI bus + control pins, bundled so `main` stays within
/// embassy's argument cap when it hands the peripherals over. No DC line (QSPI
/// carries the command in-band).
pub struct PanelHw {
    pub qspi: QspiDisplayTx,
    pub cs: Output<'static>,
    pub rst: Output<'static>,
    /// The AMOLED power rail (`DSI_PWR_EN`): driven high at bring-up and held for
    /// the device's lifetime. Held here so dropping it does not disconnect the pad.
    pub dsi_pwr: Output<'static>,
}

/// The touch controller's I2C bus + reset pin.
pub struct TouchHw {
    pub i2c: I2c<'static, I2C1, I2cBlocking>,
    pub rst: Output<'static>,
}

/// The touch controller on I2C1. Owns only the bus; the reset pin is pulsed
/// once during [`build`].
pub struct Touch {
    i2c: I2c<'static, I2C1, I2cBlocking>,
    nack_run: u8,
    last_reinit: Instant,
}

impl Touch {
    /// CST820 bring-up after the reset pulse, in point mode (Waveshare's BSP):
    /// data-start, disable auto-sleep, polling work mode, point read mode.
    fn init(&mut self) {
        block_for(Duration::from_millis(TOUCH_INIT_SETTLE_MS));
        for reg in [&[0x15, 0x01], &[0xFE, 0xFF], &[0x00, 0x00], &[0xFA, 0x60]] {
            for attempt in 0..TOUCH_INIT_ATTEMPTS {
                if self.i2c.blocking_write(CST820_ADDR, reg).is_ok() {
                    break;
                }
                if attempt + 1 < TOUCH_INIT_ATTEMPTS {
                    block_for(Duration::from_millis(TOUCH_INIT_RETRY_MS));
                }
            }
        }
    }

    /// Read the CST820 product ID register (0xA7). Returns 0xB7 on a genuine CST820.
    fn read_id(&mut self) -> Option<u8> {
        let mut buf = [0u8; 1];
        match self.i2c.blocking_write_read(CST820_ADDR, &[0xA7], &mut buf) {
            Ok(()) => Some(buf[0]),
            Err(_) => None,
        }
    }

    /// CST820 read: six-byte report at register `0x01`. No ack mechanism — the
    /// controller latches the next report on its own.
    fn read_report(&mut self) -> Option<rsk_ui::Point> {
        let mut buf = [0u8; 6];
        match self.i2c.blocking_write_read(CST820_ADDR, &[0x01], &mut buf) {
            Ok(()) => {
                self.nack_run = 0;
                // CST820 reports coordinates in native panel resolution (368×448),
                // not 12-bit (0-4095). Use them directly — no scaling needed.
                rsk_ui::touch::parse_cst820(&buf)
            }
            Err(_) => {
                self.nack_run = self.nack_run.saturating_add(1);
                if self.nack_run >= TOUCH_NACK_HEAL_RUN
                    && self.last_reinit.elapsed().as_millis() >= TOUCH_REINIT_COOLDOWN_MS
                {
                    self.init();
                    self.last_reinit = Instant::now();
                    self.nack_run = 0;
                }
                None
            }
        }
    }
}

impl TouchPad for Touch {
    /// Read the first finger's coordinate, if any, then clear the report so the
    /// controller serves the next one. Any I2C error reads as "no touch". The
    /// CST820 reports coordinates in native panel resolution (368×448).
    fn read(&mut self) -> Option<rsk_ui::Point> {
        self.read_report()
    }
}

/// The board verbs and firmware globals the flow reaches through.
pub struct DisplayHooks {
    // The CST820 reset (GPIO5), held so its pad isn't disconnected on drop (an
    // embassy `Output` sets funcsel = Null when dropped); never toggled after build.
    #[allow(dead_code)]
    tp_rst: Output<'static>,
    /// The display-sleep wake button (the board's BAT_PWR / a `WAKE_PIN` GPIO) paired
    /// with its `active_high` polarity, or `None` when `WAKE_PIN=none` (touch-only
    /// wake). Polled while asleep.
    wake_btn: Option<(Input<'static>, bool)>,
}

// No `set_backlight` override: the AMOLED has no backlight, so the trait's no-op
// default is the right behaviour. Sleep/wake darkens the panel by clearing to
// black (`rsk_display::power`), which on an AMOLED turns the pixels off.
impl rsk_display::Hooks for DisplayHooks {
    fn sweep_dead_stack(&mut self) {
        crate::sweep::dead_stack();
    }

    fn wake_pressed(&self) -> bool {
        match &self.wake_btn {
            Some((btn, active_high)) => {
                if *active_high {
                    btn.is_high()
                } else {
                    btn.is_low()
                }
            }
            None => false,
        }
    }

    fn led_status(&self) -> u8 {
        crate::led::status()
    }

    fn set_led_status(&mut self, status: u8) {
        crate::led::set_status(status);
    }

    fn attach_elapsed_ms(&self) -> u64 {
        crate::usb_attach::elapsed_ms()
    }

    fn host_request_pending_after(&self, since: Instant) -> bool {
        crate::worker::host_request_pending_after(since)
    }

    fn host_request_pending(&self) -> bool {
        crate::worker::host_request_pending()
    }

    fn request_reboot(&mut self, bootsel: bool) {
        crate::vendor::request_reboot(bootsel);
    }

    fn reboot_pending(&self) -> bool {
        crate::vendor::reboot_pending()
    }

    fn note_local_piv_changed(&mut self) {
        crate::handler::note_local_piv_changed();
    }

    fn note_local_pin_changed(&mut self) {
        crate::handler::note_local_pin_changed();
    }

    /// The same worker signal, because its whole effect is what both events need:
    /// end the RAM `pinUvAuthToken` before either transport's next FIDO command. They
    /// stay mapped together only while that holds — a re-key-*specific* side effect
    /// added there would then fire on a failed check too.
    fn note_local_pin_failed(&mut self) {
        crate::handler::note_local_pin_changed();
    }

    fn secure_boot_enabled(&self) -> bool {
        use rsk_rescue::Platform as _;
        // A pure OTP read (no flash / no shared borrow) — true only on a fused,
        // secure-boot device, where the boot ROM actually verifies the image
        // signature on next boot.
        crate::rescue_platform::RescuePlatform
            .secure_boot_status()
            .enabled
    }

    fn set_up_pending(&mut self, pending: bool) {
        crate::presence::set_up_pending(pending);
    }

    fn set_cancel_requested(&mut self, requested: bool) {
        crate::presence::set_cancel_requested(requested);
    }

    fn cancel_requested(&self) -> bool {
        crate::presence::cancel_requested()
    }

    fn presence_timeout_ms(&self) -> u32 {
        crate::presence::presence_timeout_ms()
    }

    fn set_presence_timeout_ms(&mut self, ms: u32) {
        crate::presence::set_presence_timeout_ms(ms);
    }

    fn rsa_search_progress(
        &mut self,
        nbits: usize,
        rng: &mut dyn rsk_sdk::Rng,
        on_tick: &mut dyn FnMut(),
    ) -> Option<Box<RsaKey>> {
        crate::core1::run_rsa_search_progress(nbits, rng, on_tick)
    }
}

/// Build and initialize the panel + touch from the raw peripherals, then hand them
/// to the flow. Blocking (~370 ms of panel/touch reset) — `main` calls this *after*
/// the USB task is spawned, so the interrupt executor keeps enumerating while these
/// busy-waits run on the thread executor; enumeration is never delayed.
pub fn build(
    panel: PanelHw,
    touch: TouchHw,
    info: DeviceInfo,
    cells: Parked,
    rng: &'static RefCell<FidoRng>,
    wake_btn: Option<(Input<'static>, bool)>,
) -> Ui {
    let PanelHw {
        qspi,
        cs,
        rst,
        dsi_pwr,
    } = panel;
    let TouchHw {
        i2c,
        rst: mut tp_rst,
    } = touch;

    let mut damage_key_bytes = [0u8; 16];
    rsk_sdk::Rng::fill(&mut *rng.borrow_mut(), &mut damage_key_bytes);
    let damage_key = [
        u64::from_le_bytes(damage_key_bytes[..8].try_into().unwrap()),
        u64::from_le_bytes(damage_key_bytes[8..].try_into().unwrap()),
    ];

    // CO5300: the 240x320 scene mapped onto the 368x448 panel (X+16). Init is
    // fixed — the panel ships non-inverted RGB565, so no inversion/order knobs.
    let panel = Panel::new(qspi, cs, rst, dsi_pwr, damage_key);

    // Reset pulse (high → low → high): the CST820 holds the low phase 20 ms (its
    // BSP); the 50 ms high tail follows.
    tp_rst.set_high();
    block_for(Duration::from_millis(20));
    tp_rst.set_low();
    block_for(Duration::from_millis(20));
    tp_rst.set_high();
    block_for(Duration::from_millis(50));
    let mut touch = Touch {
        i2c,
        nack_run: 0,
        last_reinit: Instant::now(),
    };
    touch.init();

    // Diagnostic: read the CST820 product ID (reg 0xA7, expect 0xB7).
    // If the ID is wrong, the board has a different touch chip and the CST820
    // driver will not work. Panic with the actual ID so we know what chip is present.
    let id = touch.read_id().unwrap_or(0xFF);
    if id != 0xB7 {
        panic!("Wrong touch chip ID: expected 0xB7 (CST820), got {id:#04x}");
    }

    let hooks = DisplayHooks { tp_rst, wake_btn };
    Ui::new(panel, touch, hooks, info, cells)
}

/// The ambient status screen. `#[embassy_executor::task]` cannot be generic, so
/// this monomorphic wrapper is what the spawner takes; the loop itself is
/// [`rsk_display::status_loop`].
#[embassy_executor::task]
pub async fn status_task(ui: &'static RefCell<Ui>, cells: Parked) {
    rsk_display::status_loop(ui, cells).await;
}
