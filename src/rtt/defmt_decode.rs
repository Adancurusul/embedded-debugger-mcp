//! defmt log decoding for RTT up-channel bytes.
//!
//! Firmware that uses [`defmt`](https://defmt.ferrous-systems.com/) writes compact
//! frames onto an RTT channel and stores the format strings in the ELF `.defmt`
//! section. This module loads that table with `defmt-decoder` (the same library
//! probe-rs uses for `probe-rs run`) and turns channel bytes into text.
//!
//! An ELF with no `.defmt` section produces no table. Callers then keep the
//! plain-text RTT path.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use defmt_decoder::{DecodeError, Locations, StreamDecoder, Table};

use crate::error::{DebugError, Result};

/// How many log sites the loaded table contains, and which wire encoding it uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefmtLoad {
    /// The ELF has a `.defmt` table and decoding is armed.
    Enabled { sites: usize, encoding: String },
    /// The ELF parsed, and it has no `.defmt` section.
    NoTable,
}

/// Whether a particular read should run the defmt decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefmtMode {
    /// Decode when a table is loaded and the session has not disabled defmt.
    Auto,
    /// Decode this buffer. Without a table, fall back to plain text and say so.
    ForceOn,
    /// Return the historical plain-text / hex view.
    ForceOff,
}

/// One decoded RTT payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RttDataView {
    /// Historical plain-text or hex rendering.
    Plain(String),
    /// `ForceOn` was set, but this session has no `.defmt` table.
    PlainFallback { text: String, note: String },
    /// Frames from the defmt stream decoder.
    Defmt(DecodedLogs),
}

/// Lines produced from one chunk of a defmt stream.
///
/// The decoder keeps leftover bytes, so a frame split across `rtt_read` calls
/// is completed on a later call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedLogs {
    pub lines: Vec<String>,
    pub warnings: Vec<String>,
    /// `true` when this chunk did not finish a frame.
    pub pending: bool,
}

/// Render a view for `rtt_read`.
///
/// The optional label is `Some("defmt")` when the bytes were decoded. Plain
/// and fallback views leave it unset so the historical message shape stays.
pub fn render_rtt_read(view: &RttDataView) -> (Option<&'static str>, String) {
    match view {
        RttDataView::Plain(text) => (None, text.clone()),
        RttDataView::PlainFallback { text, note } => (None, format!("{text}\n\n{note}")),
        RttDataView::Defmt(logs) => (Some("defmt"), render_logs(logs)),
    }
}

fn render_logs(logs: &DecodedLogs) -> String {
    if !logs.lines.is_empty() {
        let mut body = logs.lines.join("\n");
        if !logs.warnings.is_empty() {
            body.push_str("\n\n");
            body.push_str(&logs.warnings.join("\n"));
        }
        body
    } else if !logs.warnings.is_empty() {
        logs.warnings.join("\n")
    } else if logs.pending {
        "(incomplete defmt frame; waiting for more bytes)".to_string()
    } else {
        "No data available".to_string()
    }
}

/// Format RTT bytes the way `rtt_read` did before defmt support.
///
/// Empty input, printable ASCII, mixed text, and non-UTF-8 bytes each keep
/// their previous rendering.
pub fn format_plain_rtt(data: &[u8]) -> String {
    if data.is_empty() {
        return "No data available".to_string();
    }

    match String::from_utf8(data.to_vec()) {
        Ok(text) => {
            if text
                .chars()
                .all(|c| c.is_ascii_graphic() || c.is_ascii_whitespace())
            {
                format!("Text: {text}")
            } else {
                format!("Mixed: {text} (hex: {})", hex::encode(data))
            }
        }
        Err(_) => format!("Binary data (hex): {}", hex::encode(data)),
    }
}

struct DefmtTable {
    table: Table,
    locs: Option<Locations>,
}

/// Per-session defmt table plus one stream decoder per RTT channel.
///
/// `channels` is dropped before `table`. Each channel decoder is dropped
/// before the `Arc` clone that keeps the table alive. That drop order is what
/// makes the `'static` transmute in [`open_stream`] sound.
pub(crate) struct DefmtSession {
    channels: HashMap<u32, ChannelStream>,
    table: Arc<DefmtTable>,
    sites: usize,
    encoding: String,
}

struct ChannelStream {
    decoder: Box<dyn StreamDecoder + Send + Sync>,
    table: Arc<DefmtTable>,
}

impl std::fmt::Debug for DefmtSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DefmtSession")
            .field("sites", &self.sites)
            .field("encoding", &self.encoding)
            .field("channels", &self.channels.len())
            .finish()
    }
}

impl DefmtSession {
    pub(crate) fn from_elf(elf: &[u8]) -> Result<Option<Self>> {
        let table = Table::parse(elf).map_err(|err| {
            DebugError::RttError(format!("Failed to parse defmt metadata: {err}"))
        })?;
        let Some(table) = table else {
            return Ok(None);
        };

        let locs = match table.get_locations(elf) {
            Ok(locs) => {
                if table.is_empty() || locs.is_empty() {
                    None
                } else if table.indices().all(|idx| locs.contains_key(&(idx as u64))) {
                    Some(locs)
                } else {
                    tracing::debug!("defmt location info is incomplete; omitting it");
                    None
                }
            }
            Err(err) => {
                tracing::debug!("defmt location info unavailable: {err}");
                None
            }
        };

        let sites = table.indices().count();
        let encoding = format!("{:?}", table.encoding()).to_ascii_lowercase();
        Ok(Some(Self {
            channels: HashMap::new(),
            table: Arc::new(DefmtTable { table, locs }),
            sites,
            encoding,
        }))
    }

    pub(crate) fn sites(&self) -> usize {
        self.sites
    }

    pub(crate) fn encoding(&self) -> &str {
        &self.encoding
    }

    pub(crate) fn reset_channels(&mut self) {
        self.channels.clear();
    }

    pub(crate) fn decode(&mut self, channel: u32, data: &[u8]) -> DecodedLogs {
        if !self.channels.contains_key(&channel) {
            let stream = ChannelStream::new(Arc::clone(&self.table));
            self.channels.insert(channel, stream);
        }
        self.channels
            .get_mut(&channel)
            .expect("channel decoder was just inserted")
            .push_decode(data)
    }
}

impl ChannelStream {
    fn new(table: Arc<DefmtTable>) -> Self {
        let decoder = open_stream(&table.table);
        Self { decoder, table }
    }

    fn push_decode(&mut self, data: &[u8]) -> DecodedLogs {
        self.decoder.received(data);
        let can_recover = self.table.table.encoding().can_recover();
        let mut lines = Vec::new();
        let mut warnings = Vec::new();
        // Each recovered malformed frame consumes one delimiter. Cap the loop
        // so a decoder that does not advance cannot spin.
        let spin_limit = data.len().saturating_add(8).max(8);
        let mut spins = 0;

        loop {
            spins += 1;
            if spins > spin_limit {
                warnings.push(
                    "Stopped defmt decoding after too many malformed frames; decoder reset."
                        .to_string(),
                );
                self.decoder = open_stream(&self.table.table);
                break;
            }

            match self.decoder.decode() {
                Ok(frame) => lines.push(render_frame(&frame, self.table.locs.as_ref())),
                Err(DecodeError::UnexpectedEof) => break,
                Err(DecodeError::Malformed) if can_recover => {
                    warnings.push("Skipped a malformed defmt frame.".to_string());
                }
                Err(DecodeError::Malformed) => {
                    warnings.push(format!(
                        "defmt frame was malformed and this encoding cannot resync. Raw bytes: {}",
                        hex::encode(data)
                    ));
                    self.decoder = open_stream(&self.table.table);
                    break;
                }
            }
        }

        let pending = lines.is_empty() && warnings.is_empty() && !data.is_empty();
        DecodedLogs {
            lines,
            warnings,
            pending,
        }
    }
}

fn render_frame(frame: &defmt_decoder::Frame<'_>, locs: Option<&Locations>) -> String {
    let mut rendered = frame.display(false).to_string();
    if let Some(loc) = locs.and_then(|locs| locs.get(&frame.index())) {
        let _ = write!(rendered, "\n└─ {}:{}", loc.file.display(), loc.line);
    }
    rendered
}

/// Create a stream decoder and erase its borrow of `table`.
///
/// # Safety invariant
///
/// The returned decoder holds a reference into `table`. Callers must drop the
/// decoder before the `Table` (see [`DefmtSession`] field order). This is the
/// same lifetime extension probe-rs uses for its RTT defmt processor.
fn open_stream(table: &Table) -> Box<dyn StreamDecoder + Send + Sync> {
    let decoder = table.new_stream_decoder();
    // SAFETY: caller keeps `table` alive until this box is dropped.
    unsafe {
        std::mem::transmute::<
            Box<dyn StreamDecoder + Send + Sync + '_>,
            Box<dyn StreamDecoder + Send + Sync>,
        >(decoder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::write::{Object, Symbol, SymbolSection};
    use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

    fn log_symbol(data: &str) -> String {
        let data = data.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            r#"{{"package":"pkg","tag":"defmt_info","data":"{data}","disambiguator":"a","crate_name":"crate"}}"#
        )
    }

    /// ELF whose `.defmt.*` symbols match what `defmt-decoder` expects.
    fn elf_with_logs(logs: &[(u64, &str)], encoding: &str) -> Vec<u8> {
        let mut object = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
        object.add_file_symbol(b"defmt-fixture".to_vec());

        for (index, (address, data)) in logs.iter().enumerate() {
            let section = object.add_section(
                Vec::new(),
                format!(".defmt.{index}").into_bytes(),
                object::SectionKind::ReadOnlyData,
            );
            let bytes = vec![0u8];
            object.set_section_data(section, bytes.clone(), 1);
            object.add_symbol(Symbol {
                name: log_symbol(data).into_bytes(),
                value: *address,
                size: bytes.len() as u64,
                kind: SymbolKind::Data,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Section(section),
                flags: SymbolFlags::None,
            });
        }

        for name in [
            "_defmt_version_ = 4".to_string(),
            format!("_defmt_encoding_ = {encoding}"),
        ] {
            object.add_symbol(Symbol {
                name: name.into_bytes(),
                value: 0,
                size: 0,
                kind: SymbolKind::Data,
                scope: SymbolScope::Compilation,
                weak: false,
                section: SymbolSection::Absolute,
                flags: SymbolFlags::None,
            });
        }

        object.write().expect("write fixture ELF")
    }

    fn elf_without_defmt() -> Vec<u8> {
        let mut object = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
        object.add_file_symbol(b"plain-firmware".to_vec());
        let section = object.add_section(Vec::new(), b".text".to_vec(), object::SectionKind::Text);
        object.set_section_data(section, vec![0x00, 0xbf], 2);
        object.write().expect("write plain ELF")
    }

    fn raw_frame(index: u16, args: &[u8]) -> Vec<u8> {
        let mut frame = index.to_le_bytes().to_vec();
        frame.extend_from_slice(args);
        frame
    }

    #[test]
    fn decodes_defmt_frame_to_text() {
        const INDEX: u16 = 0x20;
        let elf = elf_with_logs(&[(INDEX as u64, "sensor={=u8}")], "raw");
        let mut session = DefmtSession::from_elf(&elf)
            .expect("parse")
            .expect("table present");
        assert_eq!(session.sites(), 1);
        assert_eq!(session.encoding(), "raw");

        let logs = session.decode(0, &raw_frame(INDEX, &[7]));
        assert!(logs.warnings.is_empty(), "{:?}", logs.warnings);
        assert!(!logs.pending);
        assert_eq!(logs.lines, vec!["INFO sensor=7".to_string()]);
    }

    #[test]
    fn split_raw_frame_completes_on_the_next_chunk() {
        const INDEX: u16 = 0x20;
        let elf = elf_with_logs(&[(INDEX as u64, "hello")], "raw");
        let mut session = DefmtSession::from_elf(&elf).unwrap().unwrap();
        let frame = raw_frame(INDEX, &[]);

        let first = session.decode(0, &frame[..1]);
        assert!(first.lines.is_empty(), "{first:?}");
        assert!(first.pending, "{first:?}");

        let second = session.decode(0, &frame[1..]);
        assert!(second.warnings.is_empty(), "{:?}", second.warnings);
        assert!(!second.pending);
        assert_eq!(second.lines, vec!["INFO hello".to_string()]);
    }

    #[test]
    fn elf_without_defmt_section_has_no_table() {
        let elf = elf_without_defmt();
        let session = DefmtSession::from_elf(&elf).expect("plain ELF parses");
        assert!(session.is_none());
    }

    #[test]
    fn manager_keeps_plain_text_without_defmt_table() {
        let mut manager = crate::rtt::RttManager::new();
        let load = manager.load_defmt_elf(&elf_without_defmt()).unwrap();
        assert_eq!(load, DefmtLoad::NoTable);
        assert!(!manager.defmt_is_active());

        let view = manager.interpret_channel(0, b"hello\n", DefmtMode::Auto);
        assert_eq!(view, RttDataView::Plain("Text: hello\n".to_string()));

        let forced = manager.interpret_channel(0, b"hello\n", DefmtMode::ForceOn);
        match forced {
            RttDataView::PlainFallback { text, note } => {
                assert_eq!(text, "Text: hello\n");
                assert!(note.contains(".defmt"), "{note}");
            }
            other => panic!("expected plain fallback, got {other:?}"),
        }
    }

    #[test]
    fn manager_defmt_disabled_stays_plain_and_split_frames_decode() {
        const INDEX: u16 = 0x20;
        let elf = elf_with_logs(&[(INDEX as u64, "sensor={=u8}")], "raw");
        let frame = raw_frame(INDEX, &[7]);
        let mut manager = crate::rtt::RttManager::new();
        let load = manager.load_defmt_elf(&elf).unwrap();
        assert!(matches!(load, DefmtLoad::Enabled { sites: 1, .. }));

        // `defmt: false` on attach clears the session switch. Auto reads stay
        // plain text even though the table is loaded.
        manager.set_defmt_enabled(false);
        assert!(!manager.defmt_is_active());
        let disabled = manager.interpret_channel(0, &frame, DefmtMode::Auto);
        assert_eq!(disabled, RttDataView::Plain(format_plain_rtt(&frame)));

        manager.set_defmt_enabled(true);
        let first = manager.interpret_channel(0, &frame[..1], DefmtMode::Auto);
        match first {
            RttDataView::Defmt(logs) => {
                assert!(logs.lines.is_empty(), "{logs:?}");
                assert!(logs.pending, "{logs:?}");
            }
            other => panic!("expected a pending defmt frame, got {other:?}"),
        }
        let second = manager.interpret_channel(0, &frame[1..], DefmtMode::Auto);
        match second {
            RttDataView::Defmt(logs) => {
                assert!(logs.warnings.is_empty(), "{logs:?}");
                assert!(!logs.pending, "{logs:?}");
                assert_eq!(logs.lines, vec!["INFO sensor=7".to_string()]);
            }
            other => panic!("expected the completed defmt frame, got {other:?}"),
        }
    }

    #[test]
    fn load_defmt_elf_path_reads_table_and_missing_table_stays_plain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let with_table = dir.path().join("with-defmt.elf");
        let plain = dir.path().join("plain.elf");
        std::fs::write(&with_table, elf_with_logs(&[(0x20, "ready")], "raw")).unwrap();
        std::fs::write(&plain, elf_without_defmt()).unwrap();

        let mut manager = crate::rtt::RttManager::new();
        let load = manager.load_defmt_elf_path(&with_table).unwrap();
        assert_eq!(
            load,
            DefmtLoad::Enabled {
                sites: 1,
                encoding: "raw".to_string(),
            }
        );
        assert!(manager.defmt_is_active());

        let load = manager.load_defmt_elf_path(&plain).unwrap();
        assert_eq!(load, DefmtLoad::NoTable);
        manager.set_defmt_enabled(true);
        let view = manager.interpret_channel(0, b"hello\n", DefmtMode::Auto);
        assert_eq!(view, RttDataView::Plain("Text: hello\n".to_string()));
    }

    #[test]
    fn manager_decodes_when_table_loaded_and_can_force_plain() {
        const INDEX: u16 = 0x20;
        let elf = elf_with_logs(&[(INDEX as u64, "sensor={=u8}")], "raw");
        let mut manager = crate::rtt::RttManager::new();
        let load = manager.load_defmt_elf(&elf).unwrap();
        assert_eq!(
            load,
            DefmtLoad::Enabled {
                sites: 1,
                encoding: "raw".to_string(),
            }
        );

        let view = manager.interpret_channel(0, &raw_frame(INDEX, &[7]), DefmtMode::Auto);
        match view {
            RttDataView::Defmt(logs) => {
                assert_eq!(logs.lines, vec!["INFO sensor=7".to_string()]);
            }
            other => panic!("expected defmt view, got {other:?}"),
        }

        let plain = manager.interpret_channel(0, b"still text\n", DefmtMode::ForceOff);
        assert_eq!(plain, RttDataView::Plain("Text: still text\n".to_string()));
    }

    #[test]
    fn plain_rtt_formatting_is_unchanged() {
        assert_eq!(format_plain_rtt(b""), "No data available");
        assert_eq!(format_plain_rtt(b"hello\n"), "Text: hello\n");
        assert_eq!(
            format_plain_rtt(b"hi\x00"),
            format!("Mixed: hi\u{0} (hex: {})", hex::encode(b"hi\x00"))
        );
        assert_eq!(format_plain_rtt(&[0xff, 0xfe]), "Binary data (hex): fffe");
    }

    #[test]
    fn rzcobs_frame_decodes_like_defmt_rtt() {
        const INDEX: u16 = 0x20;
        let elf = elf_with_logs(&[(INDEX as u64, "ready")], "rzcobs");
        let mut session = DefmtSession::from_elf(&elf).expect("parse").expect("table");
        assert_eq!(session.encoding(), "rzcobs");

        // defmt-rtt's default encoding. The stream delimiter is a trailing 0.
        let mut wire = rzcobs_encode_frame(&raw_frame(INDEX, &[]));
        wire.push(0);

        let logs = session.decode(0, &wire);
        assert!(logs.warnings.is_empty(), "{logs:?}");
        assert!(!logs.pending, "{logs:?}");
        assert_eq!(logs.lines, vec!["INFO ready".to_string()]);
    }

    /// One rzCOBS frame (no `0x00` delimiter) for a defmt payload of at most 7 bytes.
    ///
    /// Mirrors `defmt-decoder`'s decoder: a `0x01..=0x7f` header covers 7 output
    /// bytes, walking the encoded slice backwards. `Table::decode` stops at the
    /// end of the real frame, so zero padding out to 7 bytes is ignored.
    fn rzcobs_encode_frame(input: &[u8]) -> Vec<u8> {
        assert!(input.len() <= 7, "test frames fit in one rzCOBS group");
        let mut payload = [0u8; 7];
        payload[..input.len()].copy_from_slice(input);

        let mut header: u8 = 0;
        let mut literals = Vec::new();
        for slot in 0..7 {
            let byte = payload[6 - slot];
            if byte == 0 {
                header |= 1 << (6 - slot);
            } else {
                literals.push(byte);
            }
        }
        // The decoder reads the header first (it is the last encoded byte), then
        // literals while walking backwards, so literals sit in front of the header
        // in reverse slot order.
        literals.reverse();
        literals.push(header);
        literals
    }
}
