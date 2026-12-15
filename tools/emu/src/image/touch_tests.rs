// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 RS-Key contributors

use super::*;

#[test]
fn register_read_encodes_a_held_finger_then_releases_on_image_time() {
    let touch = SharedTouch::default();
    {
        let mut t = touch.lock().unwrap();
        t.point = Some((300, 400));
        t.until_ns = 800_000_000;
    }
    let mut bus = I2c::new(touch.clone());
    let ctx = &mut MmioCtx::default();
    bus.write(TARGET, CST820, 4, 0, ctx);
    bus.write(ENABLE, 1, 4, 0, ctx);
    for now in [0, 799_999_999, 800_000_000] {
        touch.lock().unwrap().now_ns = now;
        // Select register 0x01, then read the six-byte report block.
        bus.write(DATA_CMD, 0x01, 4, 0, ctx);
        for index in 0..CST820_LEN {
            bus.write(
                DATA_CMD,
                READ | if index == CST820_LEN - 1 { STOP } else { 0 },
                4,
                0,
                ctx,
            );
        }
        let report: Vec<_> = (0..CST820_LEN)
            .map(|_| bus.read(DATA_CMD, 4, ctx) as u8)
            .collect();
        assert_eq!(
            rsk_ui::touch::parse_cst820(&report),
            if now < 800_000_000 {
                Some(rsk_ui::Point::new(300, 400))
            } else {
                None
            }
        );
        bus.read(CLR_INTR, 4, ctx);
    }
    // A target that is not the CST820 aborts the transfer.
    bus.write(TARGET, 0x16, 4, 0, ctx);
    bus.write(DATA_CMD, READ | STOP, 4, 0, ctx);
    assert_ne!(bus.read(RAW_INTR_STAT, 4, ctx) & TX_ABORT, 0);
    bus.read(CLR_TX_ABRT, 4, ctx);
    assert_eq!(bus.read(RAW_INTR_STAT, 4, ctx) & TX_ABORT, 0);
}

#[test]
fn reset_holds_the_controller_off_and_reboot_keeps_a_held_finger() {
    let touch = SharedTouch::default();
    let mut bus = I2c::new(touch.clone());
    let ctx = &mut MmioCtx::default();
    bus.write(ENABLE, 1, 4, 0, ctx);
    bus.write(TARGET, CST820, 4, 0, ctx);
    {
        let mut t = touch.lock().unwrap();
        t.point = Some((300, 400));
        t.until_ns = 800_000_000;
    }
    // tp_rst low holds the controller in reset: any access aborts.
    touch.lock().unwrap().sample(0);
    bus.write(DATA_CMD, 0x01, 4, 0, ctx);
    assert_ne!(bus.read(RAW_INTR_STAT, 4, ctx) & TX_ABORT, 0);
    bus.read(CLR_TX_ABRT, 4, ctx);
    // tp_rst high releases it; the held finger survives a reboot.
    let mut state = touch.lock().unwrap();
    state.sample(TOUCH_RESET);
    assert!(!state.reset);
    assert_eq!(state.point, Some((300, 400)));
    state.reboot(700_000_000);
    assert_eq!(state.until_ns, 100_000_000);
    assert_eq!(state.point, Some((300, 400)));
}

#[test]
fn fifo_thresholds_enable_abort_clears_and_level_irq_are_observable() {
    let touch = SharedTouch::default();
    let mut bus = I2c::new(touch.clone());
    let ctx = &mut MmioCtx::default();
    bus.write(TARGET, CST820, 4, 0, ctx);
    bus.write(DATA_CMD, READ, 4, 0, ctx);
    assert_eq!(bus.read(RXFLR, 4, ctx), 0);
    bus.write(ENABLE, 1, 4, 0, ctx);
    bus.write(INTR_MASK, RX_FULL | RX_OVER | TX_ABORT, 4, 0, ctx);
    bus.write(RX_TL, 6, 4, 0, ctx);
    for _ in 0..3 {
        bus.write(DATA_CMD, 0x01, 4, 0, ctx);
        for index in 0..CST820_LEN {
            bus.write(
                DATA_CMD,
                READ | if index == CST820_LEN - 1 { STOP } else { 0 },
                4,
                0,
                ctx,
            );
        }
    }
    assert_eq!(bus.read(RXFLR, 4, ctx), FIFO_DEPTH as u32);
    assert_eq!(bus.read(INTR_STAT, 4, ctx), RX_FULL | RX_OVER);
    assert_eq!(ctx.raise_irqs, 1 << IRQ);
    ctx.raise_irqs = 0;
    bus.tick(64, ctx);
    assert_eq!(ctx.raise_irqs, 1 << IRQ);
    bus.read(CLR_RX_OVER, 4, ctx);
    for _ in 0..FIFO_DEPTH {
        bus.read(DATA_CMD, 4, ctx);
    }
    assert_eq!(bus.read(INTR_STAT, 4, ctx), 0);
    bus.read(DATA_CMD, 4, ctx);
    assert_ne!(bus.read(RAW_INTR_STAT, 4, ctx) & RX_UNDER, 0);
    bus.read(CLR_RX_UNDER, 4, ctx);
    assert_eq!(bus.read(RAW_INTR_STAT, 4, ctx) & RX_UNDER, 0);
    // A read past the report length aborts.
    bus.write(TARGET, CST820, 4, 1, ctx);
    bus.write(DATA_CMD, READ | STOP, 4, 0, ctx);
    assert_ne!(bus.read(TX_ABRT_SOURCE, 4, ctx), 0);
    bus.read(CLR_INTR, 4, ctx);
    assert_eq!(bus.read(TX_ABRT_SOURCE, 4, ctx), 0);
    bus.write(ENABLE, 0, 4, 0, ctx);
    assert_eq!(bus.read(ENABLE_STATUS, 4, ctx), 0);
    assert_eq!(bus.read(RXFLR, 4, ctx), 0);
    // While tp_rst is low the controller refuses every access.
    touch.lock().unwrap().sample(0);
    bus.write(ENABLE, 1, 4, 0, ctx);
    bus.write(TARGET, CST820, 4, 0, ctx);
    bus.write(DATA_CMD, READ | STOP, 4, 0, ctx);
    assert_ne!(bus.read(TX_ABRT_SOURCE, 4, ctx), 0);
}

#[test]
fn bring_up_register_writes_are_tolerated_before_a_read() {
    let touch = SharedTouch::default();
    {
        let mut t = touch.lock().unwrap();
        t.point = Some((300, 400));
        t.until_ns = 800_000_000;
    }
    let mut bus = I2c::new(touch.clone());
    let ctx = &mut MmioCtx::default();
    bus.write(TARGET, CST820, 4, 0, ctx);
    bus.write(ENABLE, 1, 4, 0, ctx);
    // The firmware's bring-up: four two-byte register writes, each STOP-terminated.
    for reg in [[0x15_u8, 0x01], [0xFE, 0xFF], [0x00, 0x00], [0xFA, 0x60]] {
        for (i, byte) in reg.iter().enumerate() {
            let word = u32::from(*byte) | if i == reg.len() - 1 { STOP } else { 0 };
            bus.write(DATA_CMD, word, 4, 0, ctx);
        }
    }
    assert_eq!(bus.read(RAW_INTR_STAT, 4, ctx) & TX_ABORT, 0);
    // A touch read after bring-up returns the held finger.
    bus.write(DATA_CMD, 0x01, 4, 0, ctx);
    for index in 0..CST820_LEN {
        bus.write(
            DATA_CMD,
            READ | if index == CST820_LEN - 1 { STOP } else { 0 },
            4,
            0,
            ctx,
        );
    }
    let report: Vec<_> = (0..CST820_LEN)
        .map(|_| bus.read(DATA_CMD, 4, ctx) as u8)
        .collect();
    assert_eq!(
        rsk_ui::touch::parse_cst820(&report),
        Some(rsk_ui::Point::new(300, 400))
    );
}
