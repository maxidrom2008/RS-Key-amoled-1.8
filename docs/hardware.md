<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 RS-Key contributors -->

# Hardware

RS-Key targets the Arm cores of the RP2350 family. That includes RP2354,
which puts 2 MiB of flash in the same package. The flash size, presence
input and status indicator depend on the board design.
[RP2350 datasheet](https://datasheets.raspberrypi.com/rp2350/rp2350-datasheet.pdf)

<span id="supported-boards"></span>

## The board

This fork is built for one board: the **Waveshare RP2350-Touch-AMOLED-1.8 V2**.
An RP2350 drives a 368×448 CO5300 AMOLED panel over 4-bit QSPI and reads a CST820
capacitive touch controller over I²C1. The `waveshare-amoled-18` preset sets the
16 MiB flash, BOOTSEL presence and `LED_KIND=none` — the panel is the indicator,
so there is no addressable status LED.

## Trusted display

The AMOLED panel turns the key into a *trusted display*: the operations that
matter — approving a sign-in, typing a PIN — happen on the device's own glass,
not on the host, so a compromised host cannot fake what you see or capture what
you type. Build the board's image with its display feature:

```sh
nix build .#firmware-waveshare-amoled-18
```

The preset selects 16 MiB of flash and `LED_KIND=none`; the screen handles
presence and status. See the [Trusted display guide](guides/display.md).

## Defaults and the knobs to change them

Current builds assume a 12 MHz crystal and use the RP2350's native USB port.
USB BOOTSEL lets you load the firmware without a programmer. Board settings
cover GPIO 0–29. Using GPIO 30–47 on an RP2350B or RP2354B requires firmware
changes.

Start with the `waveshare-amoled-18` preset under `firmware/boards/`; pass its
filename without `.toml` as `BOARD`. For a custom board, set the flash size and
match the presence input and LED to the wiring. See [Build options](build.md)
for the full list.

| Knob | Default | When to change it |
|---|---|---|
| `FLASH_SIZE` | `4M` | Match the flash capacity, up to 16 MiB. The linker derives the firmware and storage layout from it. |
| `KVMAIN` | `1408K` | Use `896K` with `FLASH_SIZE=2M` to leave at least 1 MiB for firmware. Keep both settings when updating a provisioned key. |
| `LED_KIND` | `ws2812` | `ws2812` for addressable RGB, `gpio` for a plain on/off LED, `pimoroni` for the fixed Pimoroni PWM wiring, `rgb_gpio` for a discrete RGB, or `none` to omit the status LED. |
| `LED_PIN` | `16` | Data GPIO for `ws2812` or output GPIO for `gpio`. |
| `LED_ORDER` | `rgb` | Set `grb` if the addressable LED's red and green are swapped. |
| `LED_POWER_PIN` | `none` | GPIO to hold high for an LED power gate. |
| `USR_LED_PIN` | `none` | GPIO of a separate onboard LED to hold off. Set `USR_LED_ACTIVE_HIGH=1` for an active-high LED. |
| `MAX_LEDS` | `1` | Compiled capacity of the addressable LED chain, up to 64. Set the active count at runtime. |
| `PRESENCE_PIN` | `bootsel` | Use BOOTSEL or set the GPIO of a dedicated button or touch sensor. A GPIO input defaults to active-low with a pull-up. |
| `PRESENCE_ACTIVE_HIGH` | `0` | Set `1` for a GPIO button or touch sensor that goes high when pressed. |

```sh
# The target board (trusted display)
nix develop -c env BOARD=waveshare-amoled-18 bash scripts/build.sh --features display
```

With LED support compiled in, `rsk hw` can change the pin, driver, wire
order and active LED count. The settings take effect on reboot. The compiled
`MAX_LEDS` caps the active count. See the [LED guide](guides/led.md).

## What the hardware does not give you

RS-Key uses the microcontroller's own OTP and Secure Boot for production
hardening. The threat model excludes lab attacks such as decapping,
microprobing, advanced fault injection and power or EM side channels. See
[Production setup](production.md), the [threat model](threat-model.md) and
[limitations](limitations.md).