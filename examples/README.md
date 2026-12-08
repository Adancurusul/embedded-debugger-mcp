# Embedded Debugger Examples

This directory contains example firmware and notes for exercising
embedded-debugger-mcp with real hardware.

## STM32_demo

[STM32_demo](STM32_demo/) is an RTT bidirectional communication demo for an
STM32G431CBTx-class target.

It demonstrates:

- 5 RTT channels: 3 up channels and 2 down channels.
- Interactive command/response over RTT.
- Fibonacci data streaming with runtime control.
- A target firmware that can be used while testing MCP flash, debug, and RTT
  workflows.

Hardware used during development: STM32G431CBTx with ST-Link V2.

Build check:

```bash
cd STM32_demo
CARGO_TARGET_DIR=/tmp/embedded-debugger-mcp-stm32-target cargo +nightly check --locked
```

See [STM32_demo/README.md](STM32_demo/README.md).

## defmt_rtt

[defmt_rtt](defmt_rtt/) is a small Cortex-M firmware that logs with `defmt`
over RTT. It exists so `rtt_attach` / `run_firmware` can be pointed at an ELF
that contains a `.defmt` section.

Build check (no probe):

```bash
cd defmt_rtt
rustup target add thumbv7em-none-eabi
cargo check --locked
```

The memory map is a starting point for an STM32F4-class part. Change
`memory.x` and the chip name before flashing a real board. See
[defmt_rtt/README.md](defmt_rtt/README.md).
