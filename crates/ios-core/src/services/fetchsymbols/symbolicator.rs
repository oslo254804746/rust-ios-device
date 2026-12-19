//! Pure-Rust 64-bit Mach-O / `dyld_shared_cache` symbolicator and HTTP batch client.
//!
//! All binary parsing is bounds-checked with zero `unsafe` code and zero panics on
//! truncated or malformed inputs.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

crate::redaction::error_debug!(SymbolError);

/// 64-bit little-endian Mach-O magic (`MH_MAGIC_64`).
pub const MH_MAGIC_64: u32 = 0xFEED_FACF;
/// Mach-O `LC_SYMTAB` load command.
pub const LC_SYMTAB: u32 = 0x02;
/// Mach-O `LC_SEGMENT_64` load command.
pub const LC_SEGMENT_64: u32 = 0x19;
/// Mach-O `LC_UUID` load command.
pub const LC_UUID: u32 = 0x1B;
/// Mach-O `LC_FUNCTION_STARTS` load command.
pub const LC_FUNCTION_STARTS: u32 = 0x26;

const MACH_HEADER_64_SIZE: usize = 32;
const LOAD_COMMAND_HEADER_SIZE: usize = 8;
const NLIST_64_SIZE: usize = 16;
const N_STAB: u8 = 0xE0;
const N_TYPE: u8 = 0x0E;
const N_UNDF: u8 = 0x00;

const DSC_MAGIC_PREFIX: &[u8] = b"dyld_v1";
const DSC_MAPPING_SIZE: usize = 32;
const DSC_IMAGE_INFO_SIZE: usize = 32;
const DSC_IMAGE_TEXT_INFO_SIZE: usize = 32;
const DSC_LOCAL_SYMBOLS_HEADER_SIZE: usize = 24;
const DSC_LOCAL_SYMBOLS_ENTRY_SIZE: usize = 12;
const DSC_LOCAL_SYMBOLS_ENTRY_64_SIZE: usize = 16;

const MAX_DIR_DEPTH: usize = 8;
const MAX_LOAD_COMMANDS: usize = 4096;
const MAX_DSC_ENTRIES: usize = 65_536;
const MAX_HTTP_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Error returned by the local Mach-O / DSC parser or remote HTTP symbolicator client.
#[derive(thiserror::Error)]
pub enum SymbolError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("symbol format error: {0}")]
    Format(String),
    #[error("symbol server error: {0}")]
    Http(String),
}

/// A symbol address entry sorted by unslid virtual address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolEntry {
    pub address: u64,
    pub name: String,
}

/// Result of resolving an image offset or virtual address to an image and optional symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolMatch {
    pub image_name: String,
    pub image_uuid: Option<String>,
    pub symbol: Option<String>,
    pub symbol_offset: Option<u64>,
    pub image_offset: u64,
}

/// Parsed 64-bit Mach-O symbol table and function-starts index.
#[derive(Debug, Clone)]
pub struct MachOImage {
    pub uuid: Option<String>,
    pub name: String,
    pub path: Option<String>,
    pub text_vmaddr: u64,
    pub text_vmsize: u64,
    symbols: Vec<SymbolEntry>,
    function_starts: Vec<u64>,
}

impl MachOImage {
    /// Parse a standalone 64-bit little-endian Mach-O image.
    pub fn parse(
        name: impl Into<String>,
        path: Option<String>,
        data: &[u8],
    ) -> Result<Self, SymbolError> {
        Self::parse_with_linkedit(name, path, data, data)
    }

    /// Parse a 64-bit little-endian Mach-O header whose `LC_SYMTAB` / `LC_FUNCTION_STARTS`
    /// file offsets refer to `linkedit_data` (for example, inside a `dyld_shared_cache`).
    pub fn parse_with_linkedit(
        name: impl Into<String>,
        path: Option<String>,
        header_data: &[u8],
        linkedit_data: &[u8],
    ) -> Result<Self, SymbolError> {
        let name = name.into();
        if header_data.len() < MACH_HEADER_64_SIZE {
            return Err(SymbolError::Format("truncated mach_header_64".into()));
        }
        let magic = read_u32_le(header_data, 0)
            .ok_or_else(|| SymbolError::Format("truncated Mach-O magic".into()))?;
        if magic != MH_MAGIC_64 {
            return Err(SymbolError::Format(format!(
                "unsupported Mach-O magic 0x{magic:08x}"
            )));
        }

        let ncmds = read_u32_le(header_data, 16)
            .ok_or_else(|| SymbolError::Format("truncated ncmds".into()))?
            as usize;
        let sizeofcmds = read_u32_le(header_data, 20)
            .ok_or_else(|| SymbolError::Format("truncated sizeofcmds".into()))?
            as usize;

        if ncmds > MAX_LOAD_COMMANDS {
            return Err(SymbolError::Format("ncmds exceeds safety limit".into()));
        }
        let cmds_end = MACH_HEADER_64_SIZE
            .checked_add(sizeofcmds)
            .ok_or_else(|| SymbolError::Format("sizeofcmds overflow".into()))?;
        let cmds = header_data
            .get(MACH_HEADER_64_SIZE..cmds_end)
            .ok_or_else(|| SymbolError::Format("load commands exceed image buffer".into()))?;

        let mut uuid: Option<String> = None;
        let mut text_vmaddr = 0u64;
        let mut text_vmsize = 0u64;
        let mut symtab: Option<(usize, usize, usize, usize)> = None;
        let mut func_starts_cmd: Option<(usize, usize)> = None;

        let mut cursor = 0usize;
        for _ in 0..ncmds {
            if cursor >= cmds.len() {
                break;
            }
            let cmd = read_u32_le(cmds, cursor)
                .ok_or_else(|| SymbolError::Format("truncated load command".into()))?;
            let cmdsize = read_u32_le(cmds, cursor + 4)
                .ok_or_else(|| SymbolError::Format("truncated load command size".into()))?
                as usize;
            if cmdsize < LOAD_COMMAND_HEADER_SIZE {
                return Err(SymbolError::Format("invalid load command size".into()));
            }
            let cmd_end = cursor
                .checked_add(cmdsize)
                .ok_or_else(|| SymbolError::Format("load command size overflow".into()))?;
            let payload = cmds
                .get(cursor..cmd_end)
                .ok_or_else(|| SymbolError::Format("truncated load command payload".into()))?;
            cursor = cmd_end;

            match cmd {
                LC_UUID => {
                    if payload.len() >= 24 {
                        uuid = read_uuid_upper(payload, 8);
                    }
                }
                LC_SEGMENT_64 => {
                    if payload.len() >= 56 {
                        let segname = read_cstr_lossy(&payload[8..24]);
                        if segname == "__TEXT" {
                            text_vmaddr = read_u64_le(payload, 24).unwrap_or(0);
                            text_vmsize = read_u64_le(payload, 32).unwrap_or(0);
                        }
                    }
                }
                LC_SYMTAB => {
                    if payload.len() >= 24 {
                        let symoff = read_u32_le(payload, 8).unwrap_or(0) as usize;
                        let nsyms = read_u32_le(payload, 12).unwrap_or(0) as usize;
                        let stroff = read_u32_le(payload, 16).unwrap_or(0) as usize;
                        let strsize = read_u32_le(payload, 20).unwrap_or(0) as usize;
                        symtab = Some((symoff, nsyms, stroff, strsize));
                    }
                }
                LC_FUNCTION_STARTS if payload.len() >= 16 => {
                    let dataoff = read_u32_le(payload, 8).unwrap_or(0) as usize;
                    let datasize = read_u32_le(payload, 12).unwrap_or(0) as usize;
                    func_starts_cmd = Some((dataoff, datasize));
                }
                _ => {}
            }
        }

        let mut symbols = match symtab {
            Some((symoff, nsyms, stroff, strsize)) => {
                parse_nlist64_table(linkedit_data, symoff, nsyms, stroff, strsize)
            }
            None => Vec::new(),
        };
        symbols.sort_by_key(|entry| entry.address);
        symbols.dedup_by(|a, b| a.address == b.address && a.name == b.name);

        let function_starts = match func_starts_cmd {
            Some((dataoff, datasize)) => {
                decode_function_starts(linkedit_data, dataoff, datasize, text_vmaddr)
            }
            None => Vec::new(),
        };

        Ok(Self {
            uuid,
            name,
            path,
            text_vmaddr,
            text_vmsize,
            symbols,
            function_starts,
        })
    }

    /// Symbols sorted by unslid virtual address.
    pub fn symbols(&self) -> &[SymbolEntry] {
        &self.symbols
    }

    /// Decoded function start addresses from `LC_FUNCTION_STARTS`.
    pub fn function_starts(&self) -> &[u64] {
        &self.function_starts
    }

    /// Return `true` when `vmaddr` lies inside this image's `__TEXT` segment.
    pub fn vmaddr_contains(&self, vmaddr: u64) -> bool {
        if self.text_vmsize == 0 {
            return false;
        }
        match self.text_vmaddr.checked_add(self.text_vmsize) {
            Some(end) => vmaddr >= self.text_vmaddr && vmaddr < end,
            None => false,
        }
    }

    /// Resolve a byte offset relative to `__TEXT` `vmaddr`.
    pub fn lookup_offset(&self, offset: u64) -> Option<SymbolMatch> {
        let vmaddr = self.text_vmaddr.checked_add(offset)?;
        self.lookup_vmaddr(vmaddr)
    }

    /// Resolve an unslid virtual address inside this image.
    pub fn lookup_vmaddr(&self, vmaddr: u64) -> Option<SymbolMatch> {
        let image_offset = vmaddr.checked_sub(self.text_vmaddr)?;
        let (symbol, symbol_offset) =
            resolve_symbol_and_offset(&self.symbols, &self.function_starts, vmaddr);
        Some(SymbolMatch {
            image_name: self.name.clone(),
            image_uuid: self.uuid.clone(),
            symbol,
            symbol_offset,
            image_offset,
        })
    }
}

/// Memory mapping entry from a `dyld_shared_cache` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DscMapping {
    pub address: u64,
    pub size: u64,
    pub file_offset: u64,
    pub max_prot: u32,
    pub init_prot: u32,
}

/// Image descriptor extracted from a `dyld_shared_cache` (unsplit or subcache).
#[derive(Debug, Clone)]
pub struct DscImage {
    pub uuid: Option<String>,
    pub path: String,
    pub name: String,
    pub load_address: u64,
    pub text_segment_size: u64,
    symbols: Vec<SymbolEntry>,
    function_starts: Vec<u64>,
}

impl DscImage {
    /// Return symbols loaded from local symbols or embedded `LC_SYMTAB`.
    pub fn symbols(&self) -> &[SymbolEntry] {
        &self.symbols
    }

    /// Return decoded function starts from embedded `LC_FUNCTION_STARTS`.
    pub fn function_starts(&self) -> &[u64] {
        &self.function_starts
    }

    /// Resolve an offset relative to `load_address`.
    pub fn lookup_offset(&self, offset: u64) -> Option<SymbolMatch> {
        let vmaddr = self.load_address.checked_add(offset)?;
        self.lookup_vmaddr(vmaddr)
    }

    /// Resolve an unslid virtual address inside this image.
    pub fn lookup_vmaddr(&self, vmaddr: u64) -> Option<SymbolMatch> {
        let image_offset = vmaddr.checked_sub(self.load_address)?;
        let (symbol, symbol_offset) =
            resolve_symbol_and_offset(&self.symbols, &self.function_starts, vmaddr);
        Some(SymbolMatch {
            image_name: self.name.clone(),
            image_uuid: self.uuid.clone(),
            symbol,
            symbol_offset,
            image_offset,
        })
    }
}

/// Parsed unsplit or subcache `dyld_shared_cache` metadata and symbol index.
#[derive(Debug, Clone)]
pub struct DyldSharedCache {
    magic: String,
    uuid: String,
    mappings: Vec<DscMapping>,
    images: Vec<DscImage>,
    uuid_index: HashMap<String, usize>,
    path_index: HashMap<String, usize>,
}

impl DyldSharedCache {
    /// Parse a single unsplit `dyld_shared_cache` buffer.
    pub fn parse(data: &[u8]) -> Result<Self, SymbolError> {
        Self::parse_with_symbols(data, None)
    }

    /// Parse a `dyld_shared_cache` buffer with an optional companion `.symbols` subcache buffer.
    pub fn parse_with_symbols(
        data: &[u8],
        symbols_subcache: Option<&[u8]>,
    ) -> Result<Self, SymbolError> {
        if data.len() < 104 || !data.starts_with(DSC_MAGIC_PREFIX) {
            return Err(SymbolError::Format(
                "buffer is not a valid dyld_shared_cache".into(),
            ));
        }

        let magic = read_cstr_lossy(&data[..16]).trim().to_string();
        let mapping_offset = read_u32_le(data, 16).unwrap_or(0) as usize;
        let mapping_count = read_u32_le(data, 20).unwrap_or(0) as usize;
        let images_offset_old = read_u32_le(data, 24).unwrap_or(0) as usize;
        let images_count_old = read_u32_le(data, 28).unwrap_or(0) as usize;
        let local_symbols_offset = read_u64_le(data, 72).unwrap_or(0);
        let local_symbols_size = read_u64_le(data, 80).unwrap_or(0);
        let uuid = read_uuid_upper(data, 88).unwrap_or_default();

        let mappings = parse_dsc_mappings(data, mapping_offset, mapping_count);

        let (images_text_offset, images_text_count) = if mapping_offset >= 152 {
            (
                read_u64_le(data, 136).unwrap_or(0),
                read_u64_le(data, 144).unwrap_or(0),
            )
        } else {
            (0, 0)
        };

        let (images_offset_new, images_count_new) = if mapping_offset >= 456 {
            (
                read_u32_le(data, 448).unwrap_or(0) as usize,
                read_u32_le(data, 452).unwrap_or(0) as usize,
            )
        } else {
            (0, 0)
        };

        let mut images = if images_text_count > 0 && images_text_offset > 0 {
            parse_dsc_images_text(data, images_text_offset, images_text_count)
        } else if images_count_new > 0 && images_offset_new > 0 {
            parse_dsc_images_legacy(data, images_offset_new, images_count_new)
        } else {
            parse_dsc_images_legacy(data, images_offset_old, images_count_old)
        };

        // Enrich images with embedded Mach-O headers/UUIDs/exports when mapped in this buffer.
        for image in &mut images {
            if let Some(file_off) = file_offset_for_vmaddr(&mappings, image.load_address) {
                if let Some(header_slice) = usize::try_from(file_off)
                    .ok()
                    .and_then(|off| data.get(off..))
                {
                    if let Ok(macho) = MachOImage::parse_with_linkedit(
                        image.name.clone(),
                        Some(image.path.clone()),
                        header_slice,
                        data,
                    ) {
                        if image.uuid.is_none() {
                            image.uuid = macho.uuid;
                        }
                        if image.text_segment_size == 0 {
                            image.text_segment_size = macho.text_vmsize;
                        }
                        if !macho.symbols.is_empty() {
                            image.symbols.extend(macho.symbols);
                        }
                        if !macho.function_starts.is_empty() {
                            image.function_starts.extend(macho.function_starts);
                        }
                    }
                }
            }
        }

        // Parse local symbols either from the companion `.symbols` subcache or from this cache.
        if let Some(sym_buf) = symbols_subcache {
            if sym_buf.len() >= 88 && sym_buf.starts_with(DSC_MAGIC_PREFIX) {
                let sym_off = read_u64_le(sym_buf, 72).unwrap_or(0);
                let sym_size = read_u64_le(sym_buf, 80).unwrap_or(0);
                attach_dsc_local_symbols(sym_buf, sym_off, sym_size, &mappings, &mut images, true);
            }
        } else if local_symbols_offset > 0
            && local_symbols_size >= DSC_LOCAL_SYMBOLS_HEADER_SIZE as u64
        {
            attach_dsc_local_symbols(
                data,
                local_symbols_offset,
                local_symbols_size,
                &mappings,
                &mut images,
                mapping_offset >= 456,
            );
        }

        images.sort_by_key(|img| img.load_address);
        let mut uuid_index = HashMap::new();
        let mut path_index = HashMap::new();
        for (idx, image) in images.iter_mut().enumerate() {
            image.symbols.sort_by_key(|s| s.address);
            image
                .symbols
                .dedup_by(|a, b| a.address == b.address && a.name == b.name);
            image.function_starts.sort_unstable();
            image.function_starts.dedup();
            if let Some(u) = image.uuid.as_deref() {
                uuid_index.insert(normalize_uuid(u), idx);
            }
            if !image.path.is_empty() {
                path_index.insert(image.path.clone(), idx);
            }
            if !image.name.is_empty() {
                path_index.entry(image.name.clone()).or_insert(idx);
            }
        }

        Ok(Self {
            magic,
            uuid,
            mappings,
            images,
            uuid_index,
            path_index,
        })
    }

    /// Load a `dyld_shared_cache` file from disk, automatically attaching a sibling `.symbols`
    /// subcache when present.
    pub fn load_path(path: &Path) -> Result<Self, SymbolError> {
        let data = std::fs::read(path)?;
        let symbols_name = format!(
            "{}.symbols",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        let symbols_path = path.with_file_name(symbols_name);
        let symbols_bytes = if symbols_path.is_file() {
            Some(std::fs::read(&symbols_path)?)
        } else {
            None
        };
        Self::parse_with_symbols(&data, symbols_bytes.as_deref())
    }

    pub fn magic(&self) -> &str {
        &self.magic
    }

    pub fn uuid(&self) -> &str {
        &self.uuid
    }

    pub fn mappings(&self) -> &[DscMapping] {
        &self.mappings
    }

    pub fn images(&self) -> &[DscImage] {
        &self.images
    }

    pub fn image_by_uuid(&self, uuid: &str) -> Option<&DscImage> {
        let idx = self.uuid_index.get(&normalize_uuid(uuid))?;
        self.images.get(*idx)
    }

    pub fn image_by_path(&self, path: &str) -> Option<&DscImage> {
        if let Some(idx) = self.path_index.get(path) {
            return self.images.get(*idx);
        }
        let base = basename(path);
        let idx = self.path_index.get(base)?;
        self.images.get(*idx)
    }

    pub fn image_by_address(&self, unslid_addr: u64) -> Option<&DscImage> {
        let pos = self
            .images
            .partition_point(|img| img.load_address <= unslid_addr);
        if pos == 0 {
            return None;
        }
        let candidate = &self.images[pos - 1];
        if candidate.text_segment_size > 0 {
            let end = candidate
                .load_address
                .checked_add(candidate.text_segment_size)?;
            if unslid_addr < end {
                return Some(candidate);
            }
            return None;
        }
        Some(candidate)
    }

    /// Resolve an unslid shared-cache virtual address.
    pub fn symbolicate_address(&self, unslid_addr: u64) -> Option<SymbolMatch> {
        self.image_by_address(unslid_addr)?
            .lookup_vmaddr(unslid_addr)
    }

    /// Resolve a slid runtime address given the shared cache slide.
    pub fn symbolicate_slid_address(&self, slid_addr: u64, slide: u64) -> Option<SymbolMatch> {
        let unslid = slid_addr.checked_sub(slide)?;
        self.symbolicate_address(unslid)
    }

    /// Resolve an offset within an image identified by UUID, full path, or basename.
    pub fn symbolicate_image_offset(&self, uuid_or_path: &str, offset: u64) -> Option<SymbolMatch> {
        let image = self
            .image_by_uuid(uuid_or_path)
            .or_else(|| self.image_by_path(uuid_or_path))?;
        image.lookup_offset(offset)
    }
}

/// Directory-backed resolver combining standalone Mach-O binaries and `dyld_shared_cache` files.
#[derive(Debug, Default)]
pub struct Symbolicator {
    images: Vec<MachOImage>,
    shared_caches: Vec<DyldSharedCache>,
    uuid_index: HashMap<String, usize>,
    path_index: HashMap<String, usize>,
}

impl Symbolicator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_macho(&mut self, image: MachOImage) {
        let idx = self.images.len();
        if let Some(uuid) = image.uuid.as_deref() {
            self.uuid_index.insert(normalize_uuid(uuid), idx);
        }
        if let Some(path) = image.path.as_deref() {
            self.path_index.insert(path.to_string(), idx);
        }
        if !image.name.is_empty() {
            self.path_index.entry(image.name.clone()).or_insert(idx);
        }
        self.images.push(image);
    }

    pub fn add_shared_cache(&mut self, cache: DyldSharedCache) {
        self.shared_caches.push(cache);
    }

    pub fn has_shared_cache(&self) -> bool {
        !self.shared_caches.is_empty()
    }

    /// Recursively scan `dir` for 64-bit Mach-O files and `dyld_shared_cache` roots.
    pub fn load_dir(dir: &Path) -> Result<Self, SymbolError> {
        let mut sym = Self::new();
        scan_symbol_dir(dir, 0, &mut sym)?;
        Ok(sym)
    }

    /// Resolve `(image_uuid_or_path, offset_or_pc)` against loaded Mach-O images and caches.
    pub fn resolve(
        &self,
        image_uuid_or_path: Option<&str>,
        offset_or_pc: u64,
    ) -> Option<SymbolMatch> {
        if let Some(key) = image_uuid_or_path {
            let norm_uuid = normalize_uuid(key);
            if let Some(&idx) = self.uuid_index.get(&norm_uuid) {
                return resolve_macho_offset_or_pc(&self.images[idx], offset_or_pc);
            }
            if let Some(&idx) = self
                .path_index
                .get(key)
                .or_else(|| self.path_index.get(basename(key)))
            {
                return resolve_macho_offset_or_pc(&self.images[idx], offset_or_pc);
            }
            for cache in &self.shared_caches {
                if let Some(image) = cache
                    .image_by_uuid(key)
                    .or_else(|| cache.image_by_path(key))
                {
                    if image.text_segment_size > 0
                        && offset_or_pc >= image.load_address
                        && offset_or_pc < image.load_address.saturating_add(image.text_segment_size)
                    {
                        return image.lookup_vmaddr(offset_or_pc);
                    }
                    return image.lookup_offset(offset_or_pc);
                }
            }
            return None;
        }

        for cache in &self.shared_caches {
            if let Some(hit) = cache.symbolicate_address(offset_or_pc) {
                return Some(hit);
            }
        }
        for image in &self.images {
            if image.vmaddr_contains(offset_or_pc) {
                if let Some(hit) = image.lookup_vmaddr(offset_or_pc) {
                    return Some(hit);
                }
            }
        }
        None
    }

    /// Resolve a slid runtime address given a shared cache or binary slide.
    pub fn resolve_slid(
        &self,
        image_uuid_or_path: Option<&str>,
        pc: u64,
        slide: u64,
    ) -> Option<SymbolMatch> {
        let unslid = pc.checked_sub(slide)?;
        self.resolve(image_uuid_or_path, unslid)
    }
}

/// One frame lookup entry for `POST /symbolicate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicateQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    pub offset: u64,
}

/// Batch request body sent to `POST /symbolicate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicateRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_version: Option<String>,
    pub queries: Vec<SymbolicateQuery>,
}

/// Single resolved symbol result returned by `POST /symbolicate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicateResult {
    #[serde(default)]
    pub image_name: Option<String>,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub offset: Option<u64>,
}

/// Batch response body returned by `POST /symbolicate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolicateResponse {
    pub results: Vec<Option<SymbolicateResult>>,
}

/// Pure-Rust HTTP/1.1 client for batch `POST /symbolicate` requests.
#[derive(Clone)]
pub struct RemoteSymbolicatorClient {
    host: String,
    port: u16,
    base_path: String,
    timeout: Duration,
}

impl std::fmt::Debug for RemoteSymbolicatorClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSymbolicatorClient")
            .field(
                "endpoint",
                &crate::redaction::diagnostic_id(&format!("{}:{}", self.host, self.port)),
            )
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl RemoteSymbolicatorClient {
    /// Construct a client targeting an `http://host[:port][/base_path]` URL.
    pub fn new(base_url: &str) -> Result<Self, SymbolError> {
        let (host, port, base_path) = parse_http_url(base_url)?;
        Ok(Self {
            host,
            port,
            base_path,
            timeout: HTTP_TIMEOUT,
        })
    }

    /// Override the request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Send a batch `POST /symbolicate` request and decode the JSON response.
    pub async fn symbolicate_batch(
        &self,
        request: &SymbolicateRequest,
    ) -> Result<SymbolicateResponse, SymbolError> {
        let body = serde_json::to_vec(request)
            .map_err(|err| SymbolError::Http(format!("serialize request failed: {err}")))?;
        let path = format!("{}/symbolicate", self.base_path);
        let host_header = if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let req_bytes = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );

        let raw_response = tokio::time::timeout(self.timeout, async {
            let mut stream = TcpStream::connect(&host_header).await?;
            stream.write_all(req_bytes.as_bytes()).await?;
            stream.write_all(&body).await?;
            stream.flush().await?;

            let mut buf = Vec::new();
            let mut limited = stream.take((MAX_HTTP_RESPONSE_BYTES + 1) as u64);
            limited.read_to_end(&mut buf).await?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
        .await
        .map_err(|_| SymbolError::Http("symbolicator request timed out".into()))??;

        if raw_response.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(SymbolError::Http(
                "symbolicator response exceeds size limit".into(),
            ));
        }

        let (status, resp_body) = parse_http_response(&raw_response)?;
        if !(200..300).contains(&status) {
            return Err(SymbolError::Http(format!(
                "symbolicator server returned HTTP {status}"
            )));
        }

        serde_json::from_slice::<SymbolicateResponse>(&resp_body)
            .map_err(|err| SymbolError::Http(format!("decode symbolicator response failed: {err}")))
    }
}

fn scan_symbol_dir(dir: &Path, depth: usize, out: &mut Symbolicator) -> Result<(), SymbolError> {
    if depth > MAX_DIR_DEPTH {
        return Ok(());
    }
    let entries = std::fs::read_dir(dir)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            scan_symbol_dir(&path, depth + 1, out)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_secondary_subcache_name(&file_name) {
            continue;
        }
        let header = match read_prefix(&path, 16) {
            Ok(prefix) => prefix,
            Err(_) => continue,
        };
        if header.starts_with(DSC_MAGIC_PREFIX) {
            if let Ok(cache) = DyldSharedCache::load_path(&path) {
                out.add_shared_cache(cache);
            }
        } else if read_u32_le(&header, 0) == Some(MH_MAGIC_64) {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(image) =
                    MachOImage::parse(file_name, Some(path.to_string_lossy().into_owned()), &bytes)
                {
                    out.add_macho(image);
                }
            }
        }
    }
    Ok(())
}

fn is_secondary_subcache_name(name: &str) -> bool {
    if name.ends_with(".symbols") || name.ends_with(".map") {
        return true;
    }
    if let Some((_, ext)) = name.rsplit_once('.') {
        return !ext.is_empty() && ext.len() <= 3 && ext.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn read_prefix(path: &Path, count: usize) -> Result<Vec<u8>, std::io::Error> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; count];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn resolve_macho_offset_or_pc(image: &MachOImage, offset_or_pc: u64) -> Option<SymbolMatch> {
    if image.vmaddr_contains(offset_or_pc) {
        return image.lookup_vmaddr(offset_or_pc);
    }
    image.lookup_offset(offset_or_pc)
}

fn parse_nlist64_table(
    data: &[u8],
    symoff: usize,
    nsyms: usize,
    stroff: usize,
    strsize: usize,
) -> Vec<SymbolEntry> {
    let Some(str_end) = stroff.checked_add(strsize) else {
        return Vec::new();
    };
    let Some(strtab) = data.get(stroff..str_end) else {
        return Vec::new();
    };
    let Some(sym_area) = data.get(symoff..) else {
        return Vec::new();
    };
    let count = nsyms.min(sym_area.len() / NLIST_64_SIZE);
    let mut out = Vec::new();
    for idx in 0..count {
        let base = idx * NLIST_64_SIZE;
        let Some(entry) = sym_area.get(base..base + NLIST_64_SIZE) else {
            break;
        };
        let n_strx = read_u32_le(entry, 0).unwrap_or(0) as usize;
        let n_type = entry[4];
        let n_value = read_u64_le(entry, 8).unwrap_or(0);
        if (n_type & N_STAB) != 0 || (n_type & N_TYPE) == N_UNDF || n_value == 0 {
            continue;
        }
        let Some(name_slice) = strtab.get(n_strx..) else {
            continue;
        };
        let name = read_cstr_lossy(name_slice);
        if !name.is_empty() {
            out.push(SymbolEntry {
                address: n_value,
                name,
            });
        }
    }
    out
}

fn decode_function_starts(
    data: &[u8],
    dataoff: usize,
    datasize: usize,
    text_vmaddr: u64,
) -> Vec<u64> {
    let Some(end) = dataoff.checked_add(datasize) else {
        return Vec::new();
    };
    let Some(bytes) = data.get(dataoff..end) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut addr = text_vmaddr;
    while cursor < bytes.len() {
        let Some((delta, next)) = read_uleb128(bytes, cursor) else {
            break;
        };
        cursor = next;
        if delta == 0 {
            break;
        }
        addr = match addr.checked_add(delta) {
            Some(v) => v,
            None => break,
        };
        out.push(addr);
    }
    out
}

fn read_uleb128(bytes: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    let mut idx = start;
    for _ in 0..10 {
        let byte = *bytes.get(idx)?;
        idx += 1;
        let low = u64::from(byte & 0x7F);
        if shift >= 64 || (shift == 63 && low > 1) {
            return None;
        }
        result |= low << shift;
        if (byte & 0x80) == 0 {
            return Some((result, idx));
        }
        shift += 7;
    }
    None
}

fn resolve_symbol_and_offset(
    symbols: &[SymbolEntry],
    function_starts: &[u64],
    vmaddr: u64,
) -> (Option<String>, Option<u64>) {
    let sym_idx = symbols.partition_point(|s| s.address <= vmaddr);
    let sym_hit = if sym_idx > 0 {
        Some(&symbols[sym_idx - 1])
    } else {
        None
    };

    let fn_idx = function_starts.partition_point(|&start| start <= vmaddr);
    let fn_hit = if fn_idx > 0 {
        Some(function_starts[fn_idx - 1])
    } else {
        None
    };

    match (sym_hit, fn_hit) {
        (Some(sym), Some(fn_addr)) if fn_addr > sym.address => {
            (Some(format!("func_0x{fn_addr:x}")), Some(vmaddr - fn_addr))
        }
        (Some(sym), _) => (Some(sym.name.clone()), Some(vmaddr - sym.address)),
        (None, Some(fn_addr)) => (Some(format!("func_0x{fn_addr:x}")), Some(vmaddr - fn_addr)),
        (None, None) => (None, None),
    }
}

fn parse_dsc_mappings(data: &[u8], offset: usize, count: usize) -> Vec<DscMapping> {
    let Some(area) = data.get(offset..) else {
        return Vec::new();
    };
    let n = count
        .min(MAX_DSC_ENTRIES)
        .min(area.len() / DSC_MAPPING_SIZE);
    let mut mappings = Vec::with_capacity(n);
    for idx in 0..n {
        let base = idx * DSC_MAPPING_SIZE;
        let Some(entry) = area.get(base..base + DSC_MAPPING_SIZE) else {
            break;
        };
        mappings.push(DscMapping {
            address: read_u64_le(entry, 0).unwrap_or(0),
            size: read_u64_le(entry, 8).unwrap_or(0),
            file_offset: read_u64_le(entry, 16).unwrap_or(0),
            max_prot: read_u32_le(entry, 24).unwrap_or(0),
            init_prot: read_u32_le(entry, 28).unwrap_or(0),
        });
    }
    mappings
}

fn parse_dsc_images_text(data: &[u8], offset: u64, count: u64) -> Vec<DscImage> {
    let Ok(offset) = usize::try_from(offset) else {
        return Vec::new();
    };
    let Ok(count) = usize::try_from(count) else {
        return Vec::new();
    };
    let Some(area) = data.get(offset..) else {
        return Vec::new();
    };
    let n = count
        .min(MAX_DSC_ENTRIES)
        .min(area.len() / DSC_IMAGE_TEXT_INFO_SIZE);
    let mut out = Vec::with_capacity(n);
    for idx in 0..n {
        let base = idx * DSC_IMAGE_TEXT_INFO_SIZE;
        let Some(entry) = area.get(base..base + DSC_IMAGE_TEXT_INFO_SIZE) else {
            break;
        };
        let uuid = read_uuid_upper(entry, 0);
        let load_address = read_u64_le(entry, 16).unwrap_or(0);
        let text_segment_size = u64::from(read_u32_le(entry, 24).unwrap_or(0));
        let path_offset = read_u32_le(entry, 28).unwrap_or(0) as usize;
        let path = data
            .get(path_offset..)
            .map(read_cstr_lossy)
            .unwrap_or_default();
        let name = basename(&path).to_string();
        out.push(DscImage {
            uuid,
            name,
            path,
            load_address,
            text_segment_size,
            symbols: Vec::new(),
            function_starts: Vec::new(),
        });
    }
    out
}

fn parse_dsc_images_legacy(data: &[u8], offset: usize, count: usize) -> Vec<DscImage> {
    let Some(area) = data.get(offset..) else {
        return Vec::new();
    };
    let n = count
        .min(MAX_DSC_ENTRIES)
        .min(area.len() / DSC_IMAGE_INFO_SIZE);
    let mut out = Vec::with_capacity(n);
    for idx in 0..n {
        let base = idx * DSC_IMAGE_INFO_SIZE;
        let Some(entry) = area.get(base..base + DSC_IMAGE_INFO_SIZE) else {
            break;
        };
        let load_address = read_u64_le(entry, 0).unwrap_or(0);
        let path_offset = read_u32_le(entry, 24).unwrap_or(0) as usize;
        let path = data
            .get(path_offset..)
            .map(read_cstr_lossy)
            .unwrap_or_default();
        let name = basename(&path).to_string();
        out.push(DscImage {
            uuid: None,
            name,
            path,
            load_address,
            text_segment_size: 0,
            symbols: Vec::new(),
            function_starts: Vec::new(),
        });
    }
    out
}

fn attach_dsc_local_symbols(
    buf: &[u8],
    local_symbols_offset: u64,
    local_symbols_size: u64,
    mappings: &[DscMapping],
    images: &mut [DscImage],
    prefer_64bit_entries: bool,
) {
    let (Ok(ls_off), Ok(ls_size)) = (
        usize::try_from(local_symbols_offset),
        usize::try_from(local_symbols_size),
    ) else {
        return;
    };
    let Some(ls_end) = ls_off.checked_add(ls_size) else {
        return;
    };
    let Some(section) = buf.get(ls_off..ls_end) else {
        return;
    };
    if section.len() < DSC_LOCAL_SYMBOLS_HEADER_SIZE {
        return;
    }

    let nlist_off = read_u32_le(section, 0).unwrap_or(0) as usize;
    let nlist_count = read_u32_le(section, 4).unwrap_or(0) as usize;
    let strings_off = read_u32_le(section, 8).unwrap_or(0) as usize;
    let strings_size = read_u32_le(section, 12).unwrap_or(0) as usize;
    let entries_off = read_u32_le(section, 16).unwrap_or(0) as usize;
    let entries_count = read_u32_le(section, 20).unwrap_or(0) as usize;

    let entry_size = if prefer_64bit_entries
        && section.get(entries_off..).is_some_and(|s| {
            entries_count
                .checked_mul(DSC_LOCAL_SYMBOLS_ENTRY_64_SIZE)
                .is_some_and(|need| need <= s.len())
        }) {
        DSC_LOCAL_SYMBOLS_ENTRY_64_SIZE
    } else {
        DSC_LOCAL_SYMBOLS_ENTRY_SIZE
    };

    let Some(entries_area) = section.get(entries_off..) else {
        return;
    };
    let count = entries_count
        .min(MAX_DSC_ENTRIES)
        .min(entries_area.len() / entry_size);

    for idx in 0..count {
        let base = idx * entry_size;
        let Some(entry) = entries_area.get(base..base + entry_size) else {
            break;
        };
        let (dylib_offset, sym_start, sym_count) = if entry_size == DSC_LOCAL_SYMBOLS_ENTRY_64_SIZE
        {
            (
                read_u64_le(entry, 0).unwrap_or(0),
                read_u32_le(entry, 8).unwrap_or(0) as usize,
                read_u32_le(entry, 12).unwrap_or(0) as usize,
            )
        } else {
            (
                u64::from(read_u32_le(entry, 0).unwrap_or(0)),
                read_u32_le(entry, 4).unwrap_or(0) as usize,
                read_u32_le(entry, 8).unwrap_or(0) as usize,
            )
        };
        if sym_count == 0 || sym_start.saturating_add(sym_count) > nlist_count {
            continue;
        }
        let target_vmaddr = vmaddr_for_file_offset(mappings, dylib_offset);
        let Some(image) = images.iter_mut().find(|img| {
            target_vmaddr == Some(img.load_address) || img.load_address == dylib_offset
        }) else {
            continue;
        };
        let Some(sym_byte_off) = sym_start
            .checked_mul(NLIST_64_SIZE)
            .and_then(|rel| nlist_off.checked_add(rel))
        else {
            continue;
        };
        image.symbols.extend(parse_nlist64_table(
            section,
            sym_byte_off,
            sym_count,
            strings_off,
            strings_size,
        ));
    }
}

fn file_offset_for_vmaddr(mappings: &[DscMapping], vmaddr: u64) -> Option<u64> {
    for mapping in mappings {
        let end = mapping.address.checked_add(mapping.size)?;
        if vmaddr >= mapping.address && vmaddr < end {
            return mapping.file_offset.checked_add(vmaddr - mapping.address);
        }
    }
    None
}

fn vmaddr_for_file_offset(mappings: &[DscMapping], file_offset: u64) -> Option<u64> {
    for mapping in mappings {
        let end = mapping.file_offset.checked_add(mapping.size)?;
        if file_offset >= mapping.file_offset && file_offset < end {
            return mapping
                .address
                .checked_add(file_offset - mapping.file_offset);
        }
    }
    None
}

fn parse_http_url(raw: &str) -> Result<(String, u16, String), SymbolError> {
    let trimmed = raw.trim();
    if trimmed.contains(['\r', '\n']) {
        return Err(SymbolError::Http("invalid characters in server URL".into()));
    }
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| SymbolError::Http("only http:// symbolicator URLs are supported".into()))?;
    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(SymbolError::Http(
            "invalid symbolicator server authority".into(),
        ));
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (v6, tail) = after_bracket
            .split_once(']')
            .ok_or_else(|| SymbolError::Http("unterminated IPv6 host".into()))?;
        let port = if tail.is_empty() {
            80
        } else if let Some(port_str) = tail.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|_| SymbolError::Http("invalid symbolicator port".into()))?
        } else {
            return Err(SymbolError::Http("invalid IPv6 authority".into()));
        };
        (v6.to_string(), port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let port = port_str
            .parse::<u16>()
            .map_err(|_| SymbolError::Http("invalid symbolicator port".into()))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        return Err(SymbolError::Http("empty symbolicator host".into()));
    }
    let base_path = path_part
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    Ok((host, port, base_path))
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), SymbolError> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| SymbolError::Http("malformed HTTP response headers".into()))?;
    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| SymbolError::Http("non-UTF-8 HTTP response headers".into()))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| SymbolError::Http("missing HTTP status line".into()))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| SymbolError::Http("invalid HTTP status code".into()))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_ascii_lowercase();
            if key == "transfer-encoding" && val.contains("chunked") {
                is_chunked = true;
            } else if key == "content-length" {
                content_length = val.parse::<usize>().ok();
            }
        }
    }

    let body = &raw[header_end + 4..];
    let decoded = if is_chunked {
        decode_chunked_body(body)?
    } else if let Some(len) = content_length {
        body.get(..len)
            .ok_or_else(|| SymbolError::Http("truncated HTTP response body".into()))?
            .to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, decoded))
}

fn decode_chunked_body(mut body: &[u8]) -> Result<Vec<u8>, SymbolError> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| SymbolError::Http("truncated chunk header".into()))?;
        let size_str = std::str::from_utf8(&body[..line_end])
            .map_err(|_| SymbolError::Http("invalid chunk size encoding".into()))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(size_str, 16)
            .map_err(|_| SymbolError::Http("invalid chunk length".into()))?;
        body = &body[line_end + 2..];
        if chunk_len == 0 {
            break;
        }
        let chunk = body
            .get(..chunk_len)
            .ok_or_else(|| SymbolError::Http("truncated chunk payload".into()))?;
        out.extend_from_slice(chunk);
        body = body
            .get(chunk_len..)
            .and_then(|rest| rest.strip_prefix(b"\r\n"))
            .ok_or_else(|| SymbolError::Http("missing chunk CRLF terminator".into()))?;
    }
    Ok(out)
}

fn normalize_uuid(uuid: &str) -> String {
    uuid.chars()
        .filter(|c| *c != '-')
        .flat_map(char::to_uppercase)
        .collect()
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn read_uuid_upper(data: &[u8], offset: usize) -> Option<String> {
    let bytes = data.get(offset..offset.checked_add(16)?)?;
    let mut raw = [0u8; 16];
    raw.copy_from_slice(bytes);
    Some(
        Uuid::from_bytes(raw)
            .hyphenated()
            .to_string()
            .to_ascii_uppercase(),
    )
}

fn read_cstr_lossy(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_uleb128(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let mut byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn build_synthetic_macho() -> Vec<u8> {
        let mut cmds = Vec::new();

        // LC_UUID (24 bytes)
        cmds.extend_from_slice(&LC_UUID.to_le_bytes());
        cmds.extend_from_slice(&24u32.to_le_bytes());
        cmds.extend_from_slice(&[0x33; 16]);

        // LC_SEGMENT_64 __TEXT (72 bytes)
        cmds.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        cmds.extend_from_slice(&72u32.to_le_bytes());
        let mut segname = [0u8; 16];
        segname[..6].copy_from_slice(b"__TEXT");
        cmds.extend_from_slice(&segname);
        cmds.extend_from_slice(&0x1_0000_0000u64.to_le_bytes()); // vmaddr
        cmds.extend_from_slice(&0x4000u64.to_le_bytes()); // vmsize
        cmds.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        cmds.extend_from_slice(&0x4000u64.to_le_bytes()); // filesize
        cmds.extend_from_slice(&[0u8; 16]); // maxprot/initprot/nsects/flags

        // Prepare payloads after headers
        let header_and_cmds = MACH_HEADER_64_SIZE + cmds.len() + 24 + 16;

        let strtab = b"\0_main\0_helper\0".to_vec();
        let symoff = header_and_cmds;
        let stroff = symoff + 3 * NLIST_64_SIZE;
        let func_off = stroff + strtab.len();

        let mut func_starts = Vec::new();
        encode_uleb128(0x1000, &mut func_starts); // _main at +0x1000
        encode_uleb128(0x100, &mut func_starts); // _helper at +0x1100
        encode_uleb128(0x80, &mut func_starts); // stripped func at +0x1180
        func_starts.push(0); // terminator

        // LC_SYMTAB (24 bytes)
        cmds.extend_from_slice(&LC_SYMTAB.to_le_bytes());
        cmds.extend_from_slice(&24u32.to_le_bytes());
        cmds.extend_from_slice(&(symoff as u32).to_le_bytes());
        cmds.extend_from_slice(&3u32.to_le_bytes()); // nsyms
        cmds.extend_from_slice(&(stroff as u32).to_le_bytes());
        cmds.extend_from_slice(&(strtab.len() as u32).to_le_bytes());

        // LC_FUNCTION_STARTS (16 bytes)
        cmds.extend_from_slice(&LC_FUNCTION_STARTS.to_le_bytes());
        cmds.extend_from_slice(&16u32.to_le_bytes());
        cmds.extend_from_slice(&(func_off as u32).to_le_bytes());
        cmds.extend_from_slice(&(func_starts.len() as u32).to_le_bytes());

        let mut buf = Vec::new();
        buf.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
        buf.extend_from_slice(&0x0100_000Cu32.to_le_bytes()); // ARM64
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        buf.extend_from_slice(&4u32.to_le_bytes()); // ncmds
        buf.extend_from_slice(&(cmds.len() as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&cmds);

        // nlist_64 entries: _main, undefined (ignored), _helper
        let mut add_sym = |strx: u32, n_type: u8, n_value: u64| {
            buf.extend_from_slice(&strx.to_le_bytes());
            buf.push(n_type);
            buf.push(1);
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&n_value.to_le_bytes());
        };
        add_sym(1, 0x0F, 0x1_0000_1000);
        add_sym(1, 0x01, 0x1_0000_9999); // N_UNDF -> skipped
        add_sym(7, 0x0F, 0x1_0000_1100);

        buf.extend_from_slice(&strtab);
        buf.extend_from_slice(&func_starts);
        buf
    }

    fn build_synthetic_dsc() -> Vec<u8> {
        let mut buf = vec![0u8; 512];
        buf[..16].copy_from_slice(b"dyld_v1   arm64e");
        let mapping_offset = 256u32;
        buf[16..20].copy_from_slice(&mapping_offset.to_le_bytes());
        buf[20..24].copy_from_slice(&1u32.to_le_bytes());
        // localSymbolsOffset / Size
        let ls_off = 352u64;
        buf[88..104].copy_from_slice(&[0x44; 16]);
        // imagesTextOffset / Count
        let images_text_off = 288u64;
        buf[136..144].copy_from_slice(&images_text_off.to_le_bytes());
        buf[144..152].copy_from_slice(&1u64.to_le_bytes());

        // Mapping: vmaddr 0x1_8000_0000..+0x2000 -> fileOffset 0x200
        let m = mapping_offset as usize;
        buf[m..m + 8].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
        buf[m + 8..m + 16].copy_from_slice(&0x2000u64.to_le_bytes());
        buf[m + 16..m + 24].copy_from_slice(&0x200u64.to_le_bytes());

        // Image text info at 288
        let path_off = 320u32;
        let t = images_text_off as usize;
        buf[t..t + 16].copy_from_slice(&[0x55; 16]);
        buf[t + 16..t + 24].copy_from_slice(&0x1_8000_1000u64.to_le_bytes());
        buf[t + 24..t + 28].copy_from_slice(&0x800u32.to_le_bytes());
        buf[t + 28..t + 32].copy_from_slice(&path_off.to_le_bytes());

        let path = b"/usr/lib/libSystem.B.dylib\0";
        buf[path_off as usize..path_off as usize + path.len()].copy_from_slice(path);

        // Local symbols section at 352
        let mut ls = Vec::new();
        let nlist_off = 24u32;
        let strings_off = nlist_off + NLIST_64_SIZE as u32;
        let strtab = b"\0_malloc\0";
        let entries_off = strings_off + strtab.len() as u32;

        ls.extend_from_slice(&nlist_off.to_le_bytes());
        ls.extend_from_slice(&1u32.to_le_bytes());
        ls.extend_from_slice(&strings_off.to_le_bytes());
        ls.extend_from_slice(&(strtab.len() as u32).to_le_bytes());
        ls.extend_from_slice(&entries_off.to_le_bytes());
        ls.extend_from_slice(&1u32.to_le_bytes());

        // nlist_64 for _malloc at 0x1_8000_1200
        ls.extend_from_slice(&1u32.to_le_bytes());
        ls.push(0x0F);
        ls.push(1);
        ls.extend_from_slice(&0u16.to_le_bytes());
        ls.extend_from_slice(&0x1_8000_1200u64.to_le_bytes());
        ls.extend_from_slice(strtab);

        // dyld_cache_local_symbols_entry: dylibOffset = 0x1200 -> vmaddr 0x1_8000_1000
        ls.extend_from_slice(&0x1200u32.to_le_bytes());
        ls.extend_from_slice(&0u32.to_le_bytes());
        ls.extend_from_slice(&1u32.to_le_bytes());

        buf[72..80].copy_from_slice(&ls_off.to_le_bytes());
        buf[80..88].copy_from_slice(&(ls.len() as u64).to_le_bytes());
        buf[ls_off as usize..ls_off as usize + ls.len()].copy_from_slice(&ls);
        buf
    }

    #[test]
    fn parses_macho_64_uuid_segment_symtab_and_function_starts() {
        let data = build_synthetic_macho();
        let img = MachOImage::parse("DemoApp", Some("/Apps/DemoApp".into()), &data)
            .expect("valid synthetic Mach-O");

        assert_eq!(
            img.uuid.as_deref(),
            Some("33333333-3333-3333-3333-333333333333")
        );
        assert_eq!(img.text_vmaddr, 0x1_0000_0000);
        assert_eq!(img.text_vmsize, 0x4000);
        assert_eq!(img.symbols().len(), 2);
        assert_eq!(
            img.function_starts(),
            &[0x1_0000_1000, 0x1_0000_1100, 0x1_0000_1180]
        );

        let main_hit = img.lookup_offset(0x1020).unwrap();
        assert_eq!(main_hit.symbol.as_deref(), Some("_main"));
        assert_eq!(main_hit.symbol_offset, Some(0x20));

        // Stripped function start closer than _helper should be reported as func_0x...
        let stripped_hit = img.lookup_vmaddr(0x1_0000_1190).unwrap();
        assert_eq!(stripped_hit.symbol.as_deref(), Some("func_0x100001180"));
        assert_eq!(stripped_hit.symbol_offset, Some(0x10));
    }

    #[test]
    fn parses_dyld_shared_cache_and_resolves_slid_and_uuid_lookups() {
        let data = build_synthetic_dsc();
        let cache = DyldSharedCache::parse(&data).expect("valid synthetic DSC");

        assert_eq!(cache.uuid(), "44444444-4444-4444-4444-444444444444");
        assert_eq!(cache.images().len(), 1);
        let hit = cache
            .symbolicate_slid_address(0x1_8000_1240 + 0x1000, 0x1000)
            .expect("slid hit");
        assert_eq!(hit.image_name, "libSystem.B.dylib");
        assert_eq!(hit.symbol.as_deref(), Some("_malloc"));
        assert_eq!(hit.symbol_offset, Some(0x40));

        let mut sym = Symbolicator::new();
        sym.add_shared_cache(cache);
        let uuid_hit = sym
            .resolve(Some("55555555-5555-5555-5555-555555555555"), 0x220)
            .expect("uuid hit");
        assert_eq!(uuid_hit.symbol.as_deref(), Some("_malloc"));
        assert_eq!(uuid_hit.symbol_offset, Some(0x20));
    }

    #[test]
    fn truncated_and_malformed_inputs_never_panic() {
        assert!(MachOImage::parse("bad", None, &[]).is_err());
        assert!(MachOImage::parse("bad", None, &[0xCF, 0xFA, 0xED, 0xFE]).is_err());
        assert!(DyldSharedCache::parse(&[]).is_err());
        assert!(DyldSharedCache::parse(b"dyld_v1   arm64e").is_err());

        // Corrupt sizeofcmds / ncmds / symoff
        let mut corrupt = vec![0u8; 64];
        corrupt[..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        corrupt[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        corrupt[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(MachOImage::parse("corrupt", None, &corrupt).is_err());

        // Truncated ULEB128
        assert!(read_uleb128(&[0x80, 0x80], 0).is_none());
        assert!(read_uleb128(&[0x80; 11], 0).is_none());
    }

    #[tokio::test]
    async fn remote_symbolicator_posts_batch_json_and_redacts_debug() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = socket.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&tmp[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n")
                    && req.windows(7).any(|w| w == b"AAA-BBB")
                {
                    break;
                }
            }
            let req_text = String::from_utf8_lossy(&req);
            assert!(req_text.starts_with("POST /symbolicate HTTP/1.1\r\n"));
            assert!(req_text.contains("AAA-BBB"));

            let body = r#"{"results":[{"image_name":"UIKitCore","symbol":"-[UIView layoutSubviews]","offset":16}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = RemoteSymbolicatorClient::new(&format!("http://{addr}")).unwrap();
        assert!(!format!("{client:?}").contains("127.0.0.1"));
        let resp = client
            .symbolicate_batch(&SymbolicateRequest {
                product_type: Some("iPhone16,2".into()),
                build_version: Some("22A3354".into()),
                queries: vec![SymbolicateQuery {
                    image_uuid: Some("AAA-BBB".into()),
                    image_path: None,
                    offset: 0x100,
                }],
            })
            .await
            .unwrap();
        assert_eq!(resp.results.len(), 1);
        let first = resp.results[0].as_ref().unwrap();
        assert_eq!(first.symbol.as_deref(), Some("-[UIView layoutSubviews]"));
        assert_eq!(first.offset, Some(16));
        server.await.unwrap();
    }
}
