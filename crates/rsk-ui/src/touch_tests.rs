// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 RS-Key contributors

use super::*;

#[test]
fn cst820_reconstructs_finger_coordinate() {
    // x=100 (0x064): high nibble 0, low byte 0x64. y=200 (0x0C8): high nibble
    // 0, low byte 0xC8. Byte 1's low nibble is the point count: 1.
    let r = [0x00, 0x01, 0x00, 0x64, 0x00, 0xC8];
    assert_eq!(parse_cst820(&r), Some(Point::new(100, 200)));
}

#[test]
fn cst820_high_nibbles_are_the_upper_four_bits() {
    // x=0x123, y=0x2C8: the high nibbles live in bytes 2 and 4.
    let r = [0x00, 0x01, 0x01, 0x23, 0x02, 0xC8];
    assert_eq!(parse_cst820(&r), Some(Point::new(0x123, 0x2C8)));
}

#[test]
fn cst820_no_points_is_none() {
    let r = [0x00, 0x00, 0x00, 0x64, 0x00, 0xC8];
    assert_eq!(parse_cst820(&r), None);
}

#[test]
fn cst820_short_report_is_none() {
    assert_eq!(parse_cst820(&[0x00, 0x01, 0x00, 0x64]), None);
    assert_eq!(parse_cst820(&[]), None);
}

#[test]
fn cst820_full_scale_is_twelve_bits_each() {
    let r = [0x00, 0x01, 0x0F, 0xFF, 0x0F, 0xFF];
    assert_eq!(parse_cst820(&r), Some(Point::new(0xFFF, 0xFFF)));
}
