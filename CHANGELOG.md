# Changelog

## Unreleased

## 0.4.0 — 2026-12-08

STM32U3 via probe-rs 0.32, defmt decoding on RTT, and a stdio handshake that
survives pre-`initialize` traffic.

### Added
- **defmt log decoding on RTT.** `rtt_attach` and `rtt_read` take an optional `elf_path`. When that ELF (or the one `run_firmware` already used) contains a `.defmt` section, up-channel bytes are decoded with `defmt-decoder` into readable lines, including frames split across reads. Plain-text RTT is unchanged when the ELF has no `.defmt` table or `defmt` is set to false. Addresses #8.
- **defmt RTT demo** at `examples/defmt_rtt`. `cargo check` only (no probe). Attach with `elf_path` so `rtt_read` returns decoded lines.

### Fixed
- Stdio handshake with MCP clients that send `server/discover` (MCP 2026-07-28 / SEP-2575) or other traffic before `initialize`. rmcp 0.3.2 treated those frames as a dead stream (`ConnectionClosed("initialized request")`). The server now answers unknown methods with JSON-RPC `-32601` and finishes the legacy handshake. Approach based on PR #9 by Alka-q. Clients called out there include Google Antigravity and recent Gemini CLI builds.

### Changed
- Bumped `probe-rs` from 0.25 to 0.32 (and added `probe-rs-debug` 0.32). STM32U3
  chips are resolved by the built-in target registry that `connect` already
  uses, the same way as other STM32 families. Upstream added the family in
  probe-rs 0.31.0 (`STM32U375*`, `STM32U385*`, for example `STM32U375CETx`).
- Adapted the probe-rs call sites to 0.32: flash erase takes a progress
  callback and an address range (`erase` / `erase_all`), image programming
  uses `ElfLoader` / `HexLoader` / `BinLoader` instead of `flashing::Format`,
  and DWARF unwind lives in `probe-rs-debug` with an explicit frame limit.

### Docs
- Safety notes: `flash_erase` type `sectors` erases by address range. probe-rs
  erases each sector fully inside that range. Erase still requires
  `security.allow_flash_erase` or `flash.allow_erase`.
- OpenOCD register reads are documented as `monitor reg <name>`. PC/SP/LR work
  across ARM and Xtensa (checked on ESP32-S3). `diagnose_fault` and
  `unwind_exception` stay Cortex-M only. `gdb_memory_map disable` is unchanged.
- MCP mode notes the SEP-2575 `server/discover` handshake. Running the binary
  with no subcommand still serves MCP over stdio.
- README (EN/ZH) and the bundled skill describe defmt usage and the
  `examples/defmt_rtt` demo.

### Tests
- Stdio: a pre-`initialize` `server/discover` (`-32601`) still accepts
  `initialize` and reaches the ready handshake.
- defmt: an ELF with a `.defmt` table loads a decoder; a missing table or
  `defmt` disabled stays plain text; a frame split across reads completes on
  the next chunk. Offline only.

### Notes
- STM32U3 is supported on the **probe-rs** backend. Pass a probe-rs package
  name such as `STM32U375CETx` or `STM32U385RGTx`.
- The OpenOCD backend is unchanged and still does not ship a chip script.
  It can talk to an STM32U3 only when the OpenOCD process you already started
  was given a target config that supports that chip (upstream OpenOCD
  `target/stm32u3x.cfg` on recent builds). This project does not vendor an
  OpenOCD U3 script. Use probe-rs for STM32U3.
- probe-rs 0.32 requires rustc 1.89 or newer. CI continues to use stable.

## 0.3.0

Dual debug backend and AI-facing crash diagnosis.

### Added
- **Dual backend** behind a single `DebugBackend` trait, selected at `connect`:
  - `probe-rs` (default) — native probe-rs; full flash and RTT support.
  - `openocd` (experimental) — talks to an already-running `openocd` over the
    GDB Remote Serial Protocol (`openocd_address`, default `127.0.0.1:3333`).
    The AI uses the same tool set for both; only `connect` differs.
- `diagnose_fault` — reads the Cortex-M SCB fault registers
  (CFSR/HFSR/MMFAR/BFAR/SHCSR/CPUID) plus PC/SP/LR in one call and returns a
  compact structured evidence bundle with the set fault bits. Reports raw
  evidence; it does not assert a root cause.
- `unwind_exception` — maps a crash to source lines. On the probe-rs backend it
  returns a full DWARF backtrace via probe-rs's own unwinder; on the OpenOCD
  backend it reads the Cortex-M exception stack frame and maps the faulting
  PC/caller LR. Requires an `elf_path` built with debug info.
- 24 MCP tools total (added `diagnose_fault`, `unwind_exception`).

### Validated on real hardware
- OpenOCD backend verified end-to-end on a real **ESP32-S3** (openocd-esp32):
  connect, memory read/write, halt/run/step/reset, and register reads
  (PC/SP/LR) are correct.

### Notes / limitations
- OpenOCD register reads use `monitor reg <name>` (openocd resolves names per
  architecture), so PC/SP/LR work across ARM/Xtensa/RISC-V. Start openocd with
  `gdb_memory_map disable` or it may reject the GDB connection.
- `diagnose_fault` and `unwind_exception` are Cortex-M specific and do not apply
  to Xtensa (ESP32) targets. Their probe-rs paths delegate to probe-rs's tested
  DWARF/register code; they are unit-tested but not yet exercised on a physical
  Cortex-M crash.

## 0.2.0

- Initial MCP server for embedded debugging via probe-rs (probe discovery,
  target sessions, memory, breakpoints, flash, RTT), CLI, and bundled skill.
</content>
