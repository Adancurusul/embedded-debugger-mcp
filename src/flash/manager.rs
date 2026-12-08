//! Flash programming manager - Real probe-rs integration

use crate::error::{DebugError, Result};
use std::path::Path;
use std::time::Instant;
use tracing::{debug, info, warn};

// Probe-rs imports
use probe_rs::{
    flashing::{
        self, BinLoader, BinOptions, DownloadOptions, ElfLoader, ElfOptions, FlashProgress,
        HexLoader, ImageLoader,
    },
    MemoryInterface, Session,
};

/// Erase operation types
#[derive(Debug, Clone)]
pub enum EraseType {
    /// Erase entire flash
    All,
    /// Erase specific sectors
    Sectors { address: u64, size: usize },
}

/// File format types
#[derive(Debug, Clone)]
pub enum FileFormat {
    Auto,
    Elf,
    Hex,
    Bin,
}

/// Erase operation result
#[derive(Debug)]
pub struct EraseResult {
    pub erase_time_ms: u64,
    pub sectors_erased: Option<usize>,
}

/// Programming operation result
#[derive(Debug)]
pub struct ProgramResult {
    pub bytes_programmed: usize,
    pub programming_time_ms: u64,
    pub verification_result: Option<bool>,
}

/// Verification result
#[derive(Debug)]
pub struct VerifyResult {
    pub success: bool,
    pub bytes_verified: usize,
    pub mismatches: Vec<VerifyMismatch>,
}

/// Verification mismatch
#[derive(Debug)]
pub struct VerifyMismatch {
    pub address: u64,
    pub expected: u8,
    pub actual: u8,
}

/// Flash manager for programming operations
pub struct FlashManager;

impl FlashManager {
    /// Create a new flash manager
    pub fn new() -> Self {
        Self
    }

    /// Erase flash memory
    pub async fn erase_flash(session: &mut Session, erase_type: EraseType) -> Result<EraseResult> {
        let start_time = Instant::now();

        match erase_type {
            EraseType::All => {
                debug!("Starting full flash erase");
                let mut progress = FlashProgress::empty();
                // Do not consume the target's RTT channels while the flash algo runs.
                flashing::erase_all(session, &mut progress, false).map_err(|e| {
                    DebugError::FlashOperationFailed(format!("Full erase failed: {}", e))
                })?;

                info!("Full flash erase completed");
                Ok(EraseResult {
                    erase_time_ms: start_time.elapsed().as_millis() as u64,
                    sectors_erased: None,
                })
            }
            EraseType::Sectors { address, size } => {
                if size == 0 {
                    return Err(DebugError::FlashOperationFailed(
                        "Sector erase size must be greater than 0".to_string(),
                    ));
                }
                let end = address.checked_add(size as u64).ok_or_else(|| {
                    DebugError::FlashOperationFailed(
                        "Sector erase range overflows the address space".to_string(),
                    )
                })?;
                debug!("Erasing flash range 0x{address:08X}..0x{end:08X}");
                let mut progress = FlashProgress::empty();
                // probe-rs erases each sector fully contained in address..end.
                flashing::erase(session, &mut progress, address, end, false).map_err(|e| {
                    DebugError::FlashOperationFailed(format!("Sector erase failed: {}", e))
                })?;

                info!(
                    "Flash range erase completed for 0x{address:08X}..0x{end:08X} ({} bytes)",
                    size
                );
                Ok(EraseResult {
                    erase_time_ms: start_time.elapsed().as_millis() as u64,
                    sectors_erased: None,
                })
            }
        }
    }

    /// Program file to flash
    pub async fn program_file(
        session: &mut Session,
        file_path: &Path,
        format: FileFormat,
        base_address: Option<u64>,
        verify: bool,
    ) -> Result<ProgramResult> {
        let start_time = Instant::now();

        // Check file existence
        if !file_path.exists() {
            return Err(DebugError::FlashOperationFailed(format!(
                "File not found: {}",
                file_path.display()
            )));
        }

        debug!("Programming file: {}", file_path.display());

        let loader = image_loader(file_path, format, base_address)?;

        // DownloadOptions::progress is a FlashProgress handler, not an Option.
        let mut options = DownloadOptions::default();
        options.verify = verify;

        flashing::download_file_with_options(session, file_path, loader, options)
            .map_err(|e| DebugError::FlashOperationFailed(format!("Programming failed: {}", e)))?;

        let elapsed = start_time.elapsed().as_millis() as u64;

        info!("File programming completed in {}ms", elapsed);

        // Since we can't get exact bytes from probe-rs API, estimate from file size
        let file_size = std::fs::metadata(file_path)
            .map(|m| m.len() as usize)
            .unwrap_or(0);

        Ok(ProgramResult {
            bytes_programmed: file_size,
            programming_time_ms: elapsed,
            verification_result: verify.then_some(true),
        })
    }

    /// Program binary data to flash
    pub async fn program_data(
        _session: &mut Session,
        data: &[u8],
        base_address: u64,
    ) -> Result<ProgramResult> {
        debug!(
            "Rejected direct flash data programming: {} bytes to address 0x{:08X}",
            data.len(),
            base_address
        );
        Err(DebugError::FlashOperationFailed(
            "Direct flash programming by memory write is disabled. Program ELF/HEX/BIN files through probe-rs flash algorithms instead."
                .to_string(),
        ))
    }

    /// Verify flash contents
    pub async fn verify_flash(
        session: &mut Session,
        expected_data: &[u8],
        address: u64,
    ) -> Result<VerifyResult> {
        debug!(
            "Verifying {} bytes at address 0x{:08X}",
            expected_data.len(),
            address
        );

        let mut core = session
            .core(0)
            .map_err(|e| DebugError::FlashOperationFailed(format!("Failed to get core: {}", e)))?;

        // Read actual data from flash
        let mut actual_data = vec![0u8; expected_data.len()];
        core.read(address, &mut actual_data).map_err(|e| {
            DebugError::FlashOperationFailed(format!("Failed to read flash: {}", e))
        })?;

        // Compare data and find mismatches
        let mut mismatches = Vec::new();
        for (i, (expected, actual)) in expected_data.iter().zip(actual_data.iter()).enumerate() {
            if expected != actual {
                mismatches.push(VerifyMismatch {
                    address: address + i as u64,
                    expected: *expected,
                    actual: *actual,
                });
            }
        }

        let success = mismatches.is_empty();

        if success {
            info!(
                "Flash verification successful: {} bytes",
                expected_data.len()
            );
        } else {
            warn!("Flash verification failed: {} mismatches", mismatches.len());
        }

        Ok(VerifyResult {
            success,
            bytes_verified: expected_data.len(),
            mismatches,
        })
    }
}

fn image_loader(
    file_path: &Path,
    format: FileFormat,
    base_address: Option<u64>,
) -> Result<Box<dyn ImageLoader>> {
    let bin = || {
        Box::new(BinLoader(BinOptions {
            base_address,
            skip: 0,
        })) as Box<dyn ImageLoader>
    };
    match format {
        FileFormat::Auto => match file_path.extension().and_then(|s| s.to_str()) {
            Some("elf") => Ok(Box::new(ElfLoader(ElfOptions::default()))),
            Some("hex") => Ok(Box::new(HexLoader)),
            Some("bin") => Ok(bin()),
            _ => Err(DebugError::FlashOperationFailed(
                "Cannot auto-detect file format".to_string(),
            )),
        },
        FileFormat::Elf => Ok(Box::new(ElfLoader(ElfOptions::default()))),
        FileFormat::Hex => Ok(Box::new(HexLoader)),
        FileFormat::Bin => Ok(bin()),
    }
}

impl Default for FlashManager {
    fn default() -> Self {
        Self::new()
    }
}
