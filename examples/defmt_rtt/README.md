# defmt over RTT

Minimal Cortex-M firmware that logs with [`defmt`](https://defmt.ferrous-systems.com/)
on SEGGER RTT. Use it to exercise `rtt_attach` / `rtt_read` decoding in
embedded-debugger-mcp. CI runs `cargo check` only; nothing here talks to a probe.

The memory map in `memory.x` is a starting point for an STM32F4-class part
(for example `STM32F407VGTx`: flash at `0x08000000`, 128 KiB SRAM at
`0x20000000`). Replace it with your chip's map before flashing.

## Build check

Stable Rust and the `thumbv7em-none-eabi` target:

```bash
rustup target add thumbv7em-none-eabi
cd examples/defmt_rtt
cargo check --locked
```

Flash with probe-rs once the map matches the board, for example:

```bash
cargo build --release
probe-rs run --chip STM32F407VGTx target/thumbv7em-none-eabi/release/defmt_rtt_demo
```

`cargo run` is not configured with a runner. Pass the chip yourself.

## Attach from MCP

The ELF contains a `.defmt` section. Point the server at that file so up-channel
bytes are decoded:

1. `list_probes`
2. `connect` with the chip's probe-rs package name
3. `run_firmware` with this ELF and RTT enabled, **or** program it and then
   `rtt_attach` with `elf_path` set to the same ELF
4. `rtt_read` on the up channel — decoded lines such as `tick 0`
5. `disconnect`

Omit `elf_path`, set `defmt` to `false`, or pass an ELF with no `.defmt`
section to keep the plain-text view.

The STM32 plain-text demo remains at
[examples/STM32_demo](../STM32_demo/README.md). That firmware uses `rtt-target`
and does not emit defmt frames.
