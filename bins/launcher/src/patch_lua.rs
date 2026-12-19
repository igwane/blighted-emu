// SPDX-License-Identifier: GPL-3.0-or-later
//! Makes the Lua-patched pak copy (`DataStrm-part3.blighted.pak`) next to the
//! official `DataStrm-part3.pak`, so the Amazon account-link pop-up cannot
//! open from Lua. The launcher runs this on Windows and on Linux before each
//! play, after the exe patch ([`crate::patch_client`]).
//!
//! This is the Rust port of `scripts/patch-client-lua.py`. The target is
//! `lyshineui/main menu/landingscreenv2.luac`. Each Lua 5.1 function in it
//! whose string constants hold one of [`AGID_SIGNATURE_STRINGS`]
//! (`TryShowAGIDLink` and `ShowAGIDLinkModal`) gets a body of one
//! `RETURN 0 1` instruction (return no values).
//!
//! The pak is a ZIP archive. The entry is read with the workspace pak reader
//! and its pure-Rust Oodle Kraken decoder, so no external helper is needed.
//! The changed entry is written back stored (method 0), as hundreds of
//! entries of that pak already are, so no Oodle encoder is needed. The copy
//! keeps every byte before the official central directory, appends the new
//! entry, then writes a new central directory that points at it.
//!
//! The official pak is never modified. The first build backs it up to
//! `DataStrm-part3.pak.orig`. A marker next to the copy skips the rebuild
//! while both paks are unchanged. Keep the target and the signature strings
//! the same as in `scripts/patch-client-lua.py`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use nw_formats::pak::{ASSETS_DIR, EntryMethod, PakArchive, PakEntry, PakError};
use nw_oodle::KrakenDecompressor;

use crate::patch_client::{FileFacts, MarkerFacts, PatchOutcome};

/// The official pak that holds the target script. Never modified.
pub const OFFICIAL_PAK_NAME: &str = "DataStrm-part3.pak";
/// The one-time backup of the official pak.
pub const BACKUP_PAK_NAME: &str = "DataStrm-part3.pak.orig";
/// The Lua-patched copy (it ends in `nw_formats::pak::PATCHED_PAK_SUFFIX`).
pub const PATCHED_PAK_NAME: &str = "DataStrm-part3.blighted.pak";
/// Marker next to the copy: the official and patched pak facts at the last build.
pub const LUA_PATCH_MARKER_NAME: &str = ".blighted.lua-patched";

/// The script that opens the Amazon account-link pop-up.
pub const TARGET_ENTRY: &str = "lyshineui/main menu/landingscreenv2.luac";
/// A function whose string constants hold one of these is stubbed. The first
/// proves the gate check (`TryShowAGIDLink`), the second the inner broadcast
/// that opens the modal (`ShowAGIDLinkModal`).
pub const AGID_SIGNATURE_STRINGS: [&[u8]; 2] = [
    b"javelin.enable-agid-account-linking",
    b"Showing AGID account link modal",
];

// ZIP format (standard, no zip64 for this pak).
const EOCD_SIGNATURE: [u8; 4] = *b"PK\x05\x06";
const CD_SIGNATURE: [u8; 4] = *b"PK\x01\x02";
const LFH_SIGNATURE: [u8; 4] = *b"PK\x03\x04";
/// The 22-byte end record plus the longest archive comment (0xFFFF).
const EOCD_MAX_TAIL: u64 = 65_557;
const EOCD_LEN: usize = 22;
/// A 32-bit ZIP field with this value means the zip64 record holds the real one.
const ZIP64_MARKER: u32 = 0xFFFF_FFFF;
const METHOD_STORE: u16 = 0;

// Lua 5.1 binary format, as the client's compiler writes it.
const LUA_SIGNATURE: &[u8] = b"\x1bLua";
/// Signature, version 0x51, official format, little endian, int 4, size_t 8,
/// instruction 4, number 8, IEEE double numbers.
const LUA_HEADER: [u8; 12] = [0x1B, b'L', b'u', b'a', 0x51, 0, 1, 4, 8, 4, 8, 0];
/// Many client scripts start with a short prefix (`04 00`) before the Lua
/// signature, which Amazon's loader expects. The prefix is kept as it is.
const AMAZON_LUAC_PREFIX_MAX: usize = 8;
const LUA_TNIL: u8 = 0;
const LUA_TBOOLEAN: u8 = 1;
const LUA_TNUMBER: u8 = 3;
const LUA_TSTRING: u8 = 4;

// Lua 5.1 instruction layout (iABC): op (6 bits) | A (8) | C (9) | B (9).
const LUA_OP_RETURN: u32 = 30;
const RETURN_A: u32 = 0;
/// B - 1 = 0 returned values.
const RETURN_B: u32 = 1;
const RETURN_C: u32 = 0;

/// Pack a Lua 5.1 `RETURN A B C` instruction.
const fn encode_return(a: u32, b: u32, c: u32) -> u32 {
    (b & 0x1FF) << 23 | (c & 0x1FF) << 14 | (a & 0xFF) << 6 | (LUA_OP_RETURN & 0x3F)
}

/// The one instruction a stubbed function runs: return no values.
pub const EARLY_RETURN_INSTRUCTION: u32 = encode_return(RETURN_A, RETURN_B, RETURN_C);

/// Make sure the Lua-patched pak next to the game's official pak is current.
/// `patched_exe` is the patched client in `Bin64`; the paks are in the
/// `assets` folder next to `Bin64`. Builds or rebuilds the copy when it is
/// missing or stale; skips the work when the marker shows both paks are
/// unchanged since the last build.
pub fn ensure_lua_patched(patched_exe: &Path) -> Result<PatchOutcome, LuaPatchError> {
    let assets = patched_exe
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from(ASSETS_DIR), |game| game.join(ASSETS_DIR));
    ensure_lua_patched_in(&assets)
}

/// [`ensure_lua_patched`] for the paks in `assets`.
fn ensure_lua_patched_in(assets: &Path) -> Result<PatchOutcome, LuaPatchError> {
    let official = assets.join(OFFICIAL_PAK_NAME);
    if !official.is_file() {
        return Err(LuaPatchError::MissingOfficial(official));
    }
    let patched = assets.join(PATCHED_PAK_NAME);
    let marker = assets.join(LUA_PATCH_MARKER_NAME);
    if let (Some(official_now), Some(patched_now), Some(recorded)) = (
        FileFacts::of(&official),
        patched.is_file().then(|| FileFacts::of(&patched)).flatten(),
        MarkerFacts::read_from(&marker),
    ) && recorded.matches(official_now, patched_now)
    {
        eprintln!(
            "lua patch: {} is already built for {} (marker {})",
            patched.display(),
            official.display(),
            marker.display()
        );
        return Ok(PatchOutcome::SkippedByMarker);
    }
    let touched = build_patched_pak(&official, &patched)?;
    let backup = assets.join(BACKUP_PAK_NAME);
    if !backup.exists() {
        fs::copy(&official, &backup).map_err(|source| LuaPatchError::Write {
            path: backup.clone(),
            source,
        })?;
        eprintln!("lua patch: backup written {}", backup.display());
    }
    eprintln!(
        "lua patch: wrote {} ({touched} function(s) stubbed)",
        patched.display()
    );
    if let (Some(official_now), Some(patched_now)) =
        (FileFacts::of(&official), FileFacts::of(&patched))
        && let Err(error) = (MarkerFacts {
            official: official_now,
            patched: patched_now,
        })
        .write_to(&marker)
    {
        eprintln!(
            "lua patch: could not write marker {}: {error} (the next launch will rebuild)",
            marker.display()
        );
    }
    Ok(PatchOutcome::Built)
}

/// Write the patched copy of `official` to `patched` through a temporary file,
/// then check it. Returns how many Lua functions were stubbed.
fn build_patched_pak(official: &Path, patched: &Path) -> Result<usize, LuaPatchError> {
    let script = read_target_script(official, false)?;
    let (patched_script, touched) = patch_lua_script(&script)?;
    for (index, needle) in &touched {
        eprintln!(
            "lua patch: stubbed Lua function {index} (matched {:?})",
            String::from_utf8_lossy(needle)
        );
    }
    let read_error = |source| LuaPatchError::Read {
        path: official.to_path_buf(),
        source,
    };
    let mut source = File::open(official).map_err(read_error)?;
    let layout =
        read_layout(&mut source).map_err(|error| error.into_error(official, read_error))?;
    let temporary = patched.with_extension("tmp");
    write_patched_pak(&mut source, &layout, &patched_script, &temporary).map_err(|error| {
        error.into_error(official, |source| LuaPatchError::Write {
            path: temporary.clone(),
            source,
        })
    })?;
    fs::rename(&temporary, patched).map_err(|source| LuaPatchError::Write {
        path: patched.to_path_buf(),
        source,
    })?;
    if !is_patched(&read_target_script(patched, true)?)? {
        return Err(LuaPatchError::VerifyFailed(patched.to_path_buf()));
    }
    Ok(touched.len())
}

/// Read the decoded target script from the pak at `path`. With
/// `require_stored`, the entry must be stored (method 0), as the copy writes it.
fn read_target_script(path: &Path, require_stored: bool) -> Result<Vec<u8>, LuaPatchError> {
    let mut archive = PakArchive::open(path)?;
    let entries = archive.entries()?;
    let matches: Vec<&PakEntry> = entries
        .iter()
        .filter(|entry| entry.path.eq_ignore_ascii_case(TARGET_ENTRY))
        .collect();
    let [target] = matches.as_slice() else {
        return Err(LuaPatchError::TargetCount {
            pak: path.to_path_buf(),
            count: matches.len(),
        });
    };
    let allowed = match target.method {
        EntryMethod::Store => true,
        EntryMethod::Oodle => !require_stored,
        EntryMethod::Deflate | EntryMethod::Other(_) => false,
    };
    if !allowed {
        return Err(LuaPatchError::UnexpectedMethod {
            pak: path.to_path_buf(),
            method: format!("{:?}", target.method),
        });
    }
    Ok(archive.read(target, &KrakenDecompressor)?)
}

/// Whether every function that holds a signature string is the one-instruction
/// early return, and there is at least one such function.
fn is_patched(script: &[u8]) -> Result<bool, LuaPatchError> {
    let (_, root) = parse_lua_script(script)?;
    let mut found_any = false;
    let mut all_stubbed = true;
    walk_protos(&root, &mut |proto| {
        if signature_match(proto).is_some() {
            found_any = true;
            all_stubbed &= proto.code == [EARLY_RETURN_INSTRUCTION];
        }
    });
    Ok(found_any && all_stubbed)
}

// ---------------------------------------------------------------------------
// ZIP layout and rewrite.
// ---------------------------------------------------------------------------

/// One central directory record, kept whole so it can be written back.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CentralRecord {
    version_made: u16,
    version_needed: u16,
    flags: u16,
    method: u16,
    mod_time: u16,
    mod_date: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    disk_start: u16,
    internal_attributes: u16,
    external_attributes: u32,
    local_header_offset: u32,
    name: Vec<u8>,
    extra: Vec<u8>,
    comment: Vec<u8>,
}

impl CentralRecord {
    fn write_to(&self, out: &mut Vec<u8>) -> Result<(), LayoutError> {
        out.extend_from_slice(&CD_SIGNATURE);
        for value in [
            self.version_made,
            self.version_needed,
            self.flags,
            self.method,
            self.mod_time,
            self.mod_date,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in [self.crc32, self.compressed_size, self.uncompressed_size] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in [
            zip_u16(self.name.len())?,
            zip_u16(self.extra.len())?,
            zip_u16(self.comment.len())?,
            self.disk_start,
            self.internal_attributes,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.external_attributes.to_le_bytes());
        out.extend_from_slice(&self.local_header_offset.to_le_bytes());
        out.extend_from_slice(&self.name);
        out.extend_from_slice(&self.extra);
        out.extend_from_slice(&self.comment);
        Ok(())
    }

    /// The local file header for this record's entry.
    fn local_header(&self) -> Result<Vec<u8>, LayoutError> {
        let mut out = Vec::new();
        out.extend_from_slice(&LFH_SIGNATURE);
        for value in [
            self.version_needed,
            self.flags,
            self.method,
            self.mod_time,
            self.mod_date,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in [self.crc32, self.compressed_size, self.uncompressed_size] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&zip_u16(self.name.len())?.to_le_bytes());
        out.extend_from_slice(&zip_u16(self.extra.len())?.to_le_bytes());
        out.extend_from_slice(&self.name);
        out.extend_from_slice(&self.extra);
        Ok(out)
    }
}

/// Where the central directory is and what it holds.
#[derive(Debug)]
struct PakLayout {
    central_offset: u64,
    records: Vec<CentralRecord>,
    comment: Vec<u8>,
}

/// Read the end record and the central directory of the pak in `file`.
fn read_layout(file: &mut File) -> Result<PakLayout, LayoutOrIo> {
    let length = file.metadata()?.len();
    let tail_start = length.saturating_sub(EOCD_MAX_TAIL);
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let at = tail
        .windows(EOCD_SIGNATURE.len())
        .rposition(|window| window == EOCD_SIGNATURE)
        .ok_or(LayoutError::NoEndRecord)?;
    let mut end = Cursor::new(&tail, at + EOCD_SIGNATURE.len());
    let _disk = end.u16()?;
    let _central_disk = end.u16()?;
    let _entries_on_disk = end.u16()?;
    let _entries_total = end.u16()?;
    let central_size = end.u32()?;
    let central_offset = end.u32()?;
    let comment_len = usize::from(end.u16()?);
    if central_size == ZIP64_MARKER || central_offset == ZIP64_MARKER {
        return Err(LayoutError::Zip64.into());
    }
    let comment = end.take(comment_len)?.to_vec();
    if end.offset != tail.len() {
        return Err(LayoutError::TrailingBytes.into());
    }
    let central_offset = u64::from(central_offset);
    file.seek(SeekFrom::Start(central_offset))?;
    let mut central = vec![0u8; usize::try_from(central_size).map_err(|_| LayoutError::Zip64)?];
    file.read_exact(&mut central)?;
    let mut records = Vec::new();
    let mut cursor = Cursor::new(&central, 0);
    while cursor.offset < central.len() {
        let start = cursor.offset;
        if cursor.take(CD_SIGNATURE.len())? != CD_SIGNATURE {
            return Err(LayoutError::BadCentralRecord(central_offset + start as u64).into());
        }
        let version_made = cursor.u16()?;
        let version_needed = cursor.u16()?;
        let flags = cursor.u16()?;
        let method = cursor.u16()?;
        let mod_time = cursor.u16()?;
        let mod_date = cursor.u16()?;
        let crc32 = cursor.u32()?;
        let compressed_size = cursor.u32()?;
        let uncompressed_size = cursor.u32()?;
        let name_len = usize::from(cursor.u16()?);
        let extra_len = usize::from(cursor.u16()?);
        let comment_len = usize::from(cursor.u16()?);
        let disk_start = cursor.u16()?;
        let internal_attributes = cursor.u16()?;
        let external_attributes = cursor.u32()?;
        let local_header_offset = cursor.u32()?;
        records.push(CentralRecord {
            version_made,
            version_needed,
            flags,
            method,
            mod_time,
            mod_date,
            crc32,
            compressed_size,
            uncompressed_size,
            disk_start,
            internal_attributes,
            external_attributes,
            local_header_offset,
            name: cursor.take(name_len)?.to_vec(),
            extra: cursor.take(extra_len)?.to_vec(),
            comment: cursor.take(comment_len)?.to_vec(),
        });
    }
    Ok(PakLayout {
        central_offset,
        records,
        comment,
    })
}

/// Write the patched pak to `destination`:
///
/// 1. Every byte before the official central directory, unchanged. The old
///    local header and data of the changed entry stay as dead space: the pak
///    loader follows the central directory, not the old header.
/// 2. A new local header and the new stored script, where the old central
///    directory started.
/// 3. The central directory with the one changed record pointing at it.
/// 4. A new end record with the official archive comment.
fn write_patched_pak(
    source: &mut File,
    layout: &PakLayout,
    script: &[u8],
    destination: &Path,
) -> Result<(), LayoutOrIo> {
    let targets: Vec<usize> = layout
        .records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.name.eq_ignore_ascii_case(TARGET_ENTRY.as_bytes()))
        .map(|(index, _)| index)
        .collect();
    let [target_index] = targets.as_slice() else {
        return Err(LayoutError::TargetCount(targets.len()).into());
    };
    let script_len = zip_u32(script.len())?;
    let new_record = CentralRecord {
        method: METHOD_STORE,
        crc32: crc32fast::hash(script),
        compressed_size: script_len,
        uncompressed_size: script_len,
        local_header_offset: zip_u32_from_u64(layout.central_offset)?,
        ..layout.records[*target_index].clone()
    };
    let local_header = new_record.local_header()?;
    let mut central = Vec::new();
    for (index, record) in layout.records.iter().enumerate() {
        if index == *target_index {
            new_record.write_to(&mut central)?;
        } else {
            record.write_to(&mut central)?;
        }
    }
    let new_central_offset = layout.central_offset + (local_header.len() + script.len()) as u64;
    let entry_count = zip_u16(layout.records.len())?;
    let mut end = Vec::with_capacity(EOCD_LEN + layout.comment.len());
    end.extend_from_slice(&EOCD_SIGNATURE);
    for value in [0u16, 0, entry_count, entry_count] {
        end.extend_from_slice(&value.to_le_bytes());
    }
    end.extend_from_slice(&zip_u32(central.len())?.to_le_bytes());
    end.extend_from_slice(&zip_u32_from_u64(new_central_offset)?.to_le_bytes());
    end.extend_from_slice(&zip_u16(layout.comment.len())?.to_le_bytes());
    end.extend_from_slice(&layout.comment);

    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)?;
    source.seek(SeekFrom::Start(0))?;
    let copied = io::copy(&mut source.take(layout.central_offset), &mut out)?;
    if copied != layout.central_offset {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    out.write_all(&local_header)?;
    out.write_all(script)?;
    out.write_all(&central)?;
    out.write_all(&end)?;
    out.sync_all()?;
    Ok(())
}

fn zip_u16(value: usize) -> Result<u16, LayoutError> {
    u16::try_from(value).map_err(|_| LayoutError::TooLarge)
}

fn zip_u32(value: usize) -> Result<u32, LayoutError> {
    u32::try_from(value).map_err(|_| LayoutError::TooLarge)
}

fn zip_u32_from_u64(value: u64) -> Result<u32, LayoutError> {
    match u32::try_from(value) {
        Ok(fits) if fits != ZIP64_MARKER => Ok(fits),
        _ => Err(LayoutError::TooLarge),
    }
}

/// A problem in the pak's ZIP structure, before the pak path is known.
#[derive(Debug, PartialEq, Eq)]
enum LayoutError {
    NoEndRecord,
    Zip64,
    TrailingBytes,
    Truncated,
    BadCentralRecord(u64),
    TargetCount(usize),
    TooLarge,
}

impl LayoutError {
    fn for_path(self, pak: &Path) -> LuaPatchError {
        let pak = pak.to_path_buf();
        let problem = match self {
            Self::TargetCount(count) => return LuaPatchError::TargetCount { pak, count },
            Self::NoEndRecord => "no end-of-central-directory record".to_owned(),
            Self::Zip64 => "zip64 archives are not supported".to_owned(),
            Self::TrailingBytes => "bytes after the end record".to_owned(),
            Self::Truncated => "the central directory ends early".to_owned(),
            Self::BadCentralRecord(offset) => {
                format!("bad central directory record at 0x{offset:X}")
            }
            Self::TooLarge => "the patched pak is too large for plain ZIP".to_owned(),
        };
        LuaPatchError::Layout { pak, problem }
    }
}

/// A layout problem or an I/O error while the pak is read or written.
#[derive(Debug)]
enum LayoutOrIo {
    Layout(LayoutError),
    Io(io::Error),
}

impl LayoutOrIo {
    /// The error for the pak at `pak`; `io_error` names the file of an I/O error.
    fn into_error(
        self,
        pak: &Path,
        io_error: impl FnOnce(io::Error) -> LuaPatchError,
    ) -> LuaPatchError {
        match self {
            Self::Layout(error) => error.for_path(pak),
            Self::Io(source) => io_error(source),
        }
    }
}

impl From<LayoutError> for LayoutOrIo {
    fn from(error: LayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<io::Error> for LayoutOrIo {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Little-endian reads from a byte slice.
struct Cursor<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8], offset: usize) -> Self {
        Self { data, offset }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], LayoutError> {
        let end = self
            .offset
            .checked_add(length)
            .filter(|end| *end <= self.data.len())
            .ok_or(LayoutError::Truncated)?;
        let out = &self.data[self.offset..end];
        self.offset = end;
        Ok(out)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], LayoutError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, LayoutError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, LayoutError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, LayoutError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, LayoutError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, LayoutError> {
        Ok(u64::from_le_bytes(self.array()?))
    }
}

// ---------------------------------------------------------------------------
// Lua 5.1 binary parser and writer (round trip).
// ---------------------------------------------------------------------------

/// One Lua 5.1 constant. A number keeps its eight bytes so it writes back unchanged.
#[derive(Debug, Clone, PartialEq)]
enum LuaConstant {
    Nil,
    Boolean(bool),
    Number([u8; 8]),
    String(Vec<u8>),
}

/// One Lua 5.1 function prototype, in a form that can be changed and written back.
#[derive(Debug, Clone, PartialEq)]
struct LuaProto {
    source: Vec<u8>,
    line_defined: i32,
    last_line_defined: i32,
    upvalue_count: u8,
    parameter_count: u8,
    is_vararg: u8,
    max_stack: u8,
    code: Vec<u32>,
    constants: Vec<LuaConstant>,
    protos: Vec<LuaProto>,
    lines: Vec<i32>,
    locals: Vec<(Vec<u8>, i32, i32)>,
    upvalue_names: Vec<Vec<u8>>,
}

/// A count field of the Lua binary, refused when negative.
fn lua_count(cursor: &mut Cursor<'_>) -> Result<usize, LuaPatchError> {
    let count = cursor.i32().map_err(lua_truncated)?;
    usize::try_from(count).map_err(|_| LuaPatchError::Lua(format!("negative count {count}")))
}

fn lua_truncated(_: LayoutError) -> LuaPatchError {
    LuaPatchError::Lua("the script ends early".to_owned())
}

fn read_lua_string(cursor: &mut Cursor<'_>) -> Result<Vec<u8>, LuaPatchError> {
    let length = cursor.u64().map_err(lua_truncated)?;
    let length = usize::try_from(length).map_err(|_| lua_truncated(LayoutError::Truncated))?;
    Ok(cursor.take(length).map_err(lua_truncated)?.to_vec())
}

fn read_proto(cursor: &mut Cursor<'_>) -> Result<LuaProto, LuaPatchError> {
    let source = read_lua_string(cursor)?;
    let line_defined = cursor.i32().map_err(lua_truncated)?;
    let last_line_defined = cursor.i32().map_err(lua_truncated)?;
    let [upvalue_count, parameter_count, is_vararg, max_stack] =
        cursor.array::<4>().map_err(lua_truncated)?;
    let code = (0..lua_count(cursor)?)
        .map(|_| cursor.u32().map_err(lua_truncated))
        .collect::<Result<_, _>>()?;
    let mut constants = Vec::new();
    for _ in 0..lua_count(cursor)? {
        let tag = cursor.u8().map_err(lua_truncated)?;
        constants.push(match tag {
            LUA_TNIL => LuaConstant::Nil,
            LUA_TBOOLEAN => LuaConstant::Boolean(cursor.u8().map_err(lua_truncated)? != 0),
            LUA_TNUMBER => LuaConstant::Number(cursor.array().map_err(lua_truncated)?),
            LUA_TSTRING => LuaConstant::String(read_lua_string(cursor)?),
            other => {
                return Err(LuaPatchError::Lua(format!(
                    "unknown constant tag {other} at offset {}",
                    cursor.offset
                )));
            }
        });
    }
    let protos = (0..lua_count(cursor)?)
        .map(|_| read_proto(cursor))
        .collect::<Result<_, _>>()?;
    let lines = (0..lua_count(cursor)?)
        .map(|_| cursor.i32().map_err(lua_truncated))
        .collect::<Result<_, _>>()?;
    let mut locals = Vec::new();
    for _ in 0..lua_count(cursor)? {
        let name = read_lua_string(cursor)?;
        let start = cursor.i32().map_err(lua_truncated)?;
        let end = cursor.i32().map_err(lua_truncated)?;
        locals.push((name, start, end));
    }
    let upvalue_names = (0..lua_count(cursor)?)
        .map(|_| read_lua_string(cursor))
        .collect::<Result<_, _>>()?;
    Ok(LuaProto {
        source,
        line_defined,
        last_line_defined,
        upvalue_count,
        parameter_count,
        is_vararg,
        max_stack,
        code,
        constants,
        protos,
        lines,
        locals,
        upvalue_names,
    })
}

fn write_lua_string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u64).to_le_bytes());
    out.extend_from_slice(value);
}

fn write_lua_count(out: &mut Vec<u8>, count: usize) -> Result<(), LuaPatchError> {
    let count = i32::try_from(count)
        .map_err(|_| LuaPatchError::Lua(format!("count {count} does not fit a Lua int")))?;
    out.extend_from_slice(&count.to_le_bytes());
    Ok(())
}

fn write_proto(out: &mut Vec<u8>, proto: &LuaProto) -> Result<(), LuaPatchError> {
    write_lua_string(out, &proto.source);
    out.extend_from_slice(&proto.line_defined.to_le_bytes());
    out.extend_from_slice(&proto.last_line_defined.to_le_bytes());
    out.extend_from_slice(&[
        proto.upvalue_count,
        proto.parameter_count,
        proto.is_vararg,
        proto.max_stack,
    ]);
    write_lua_count(out, proto.code.len())?;
    for instruction in &proto.code {
        out.extend_from_slice(&instruction.to_le_bytes());
    }
    write_lua_count(out, proto.constants.len())?;
    for constant in &proto.constants {
        match constant {
            LuaConstant::Nil => out.push(LUA_TNIL),
            LuaConstant::Boolean(value) => out.extend_from_slice(&[LUA_TBOOLEAN, u8::from(*value)]),
            LuaConstant::Number(bytes) => {
                out.push(LUA_TNUMBER);
                out.extend_from_slice(bytes);
            }
            LuaConstant::String(value) => {
                out.push(LUA_TSTRING);
                write_lua_string(out, value);
            }
        }
    }
    write_lua_count(out, proto.protos.len())?;
    for child in &proto.protos {
        write_proto(out, child)?;
    }
    write_lua_count(out, proto.lines.len())?;
    for line in &proto.lines {
        out.extend_from_slice(&line.to_le_bytes());
    }
    write_lua_count(out, proto.locals.len())?;
    for (name, start, end) in &proto.locals {
        write_lua_string(out, name);
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&end.to_le_bytes());
    }
    write_lua_count(out, proto.upvalue_names.len())?;
    for name in &proto.upvalue_names {
        write_lua_string(out, name);
    }
    Ok(())
}

/// The prefix length and the root function of a client Lua script.
fn parse_lua_script(script: &[u8]) -> Result<(usize, LuaProto), LuaPatchError> {
    let prefix_len = script
        .windows(LUA_SIGNATURE.len())
        .position(|window| window == LUA_SIGNATURE)
        .filter(|at| *at <= AMAZON_LUAC_PREFIX_MAX)
        .ok_or_else(|| LuaPatchError::Lua("no Lua 5.1 signature at the start".to_owned()))?;
    if script.get(prefix_len..prefix_len + LUA_HEADER.len()) != Some(&LUA_HEADER[..]) {
        return Err(LuaPatchError::Lua(
            "the Lua 5.1 header is not the known shape".to_owned(),
        ));
    }
    let mut cursor = Cursor::new(script, prefix_len + LUA_HEADER.len());
    let root = read_proto(&mut cursor)?;
    if cursor.offset != script.len() {
        return Err(LuaPatchError::Lua(format!(
            "{} bytes after the script",
            script.len() - cursor.offset
        )));
    }
    Ok((prefix_len, root))
}

/// Visit `proto` and every function inside it, parent first.
fn walk_protos(proto: &LuaProto, visit: &mut impl FnMut(&LuaProto)) {
    visit(proto);
    for child in &proto.protos {
        walk_protos(child, visit);
    }
}

/// [`walk_protos`] with changes allowed.
fn walk_protos_mut(proto: &mut LuaProto, visit: &mut impl FnMut(&mut LuaProto)) {
    visit(proto);
    for child in &mut proto.protos {
        walk_protos_mut(child, visit);
    }
}

/// The first signature string that one of `proto`'s string constants holds.
fn signature_match(proto: &LuaProto) -> Option<&'static [u8]> {
    AGID_SIGNATURE_STRINGS.into_iter().find(|needle| {
        proto.constants.iter().any(|constant| {
            matches!(constant, LuaConstant::String(value)
                if value.windows(needle.len()).any(|window| window == *needle))
        })
    })
}

/// Replace `proto`'s body with the one-instruction early return. The upvalue,
/// parameter and vararg counts stay, so closures already made over it still
/// work. The debug arrays are cleared with the body.
fn stub_proto(proto: &mut LuaProto) {
    proto.code = vec![EARLY_RETURN_INSTRUCTION];
    proto.max_stack = proto.max_stack.max(proto.parameter_count.saturating_add(1));
    proto.lines = vec![proto.line_defined];
    proto.locals.clear();
    proto.upvalue_names.clear();
}

/// Each stubbed function's walk index (parent first) with the string that matched.
type StubbedFunctions = Vec<(usize, &'static [u8])>;

/// Stub every function that holds a signature string. Returns the new script
/// and the stubbed functions.
fn patch_lua_script(script: &[u8]) -> Result<(Vec<u8>, StubbedFunctions), LuaPatchError> {
    let (prefix_len, mut root) = parse_lua_script(script)?;
    let mut touched = Vec::new();
    let mut index = 0;
    walk_protos_mut(&mut root, &mut |proto| {
        if let Some(needle) = signature_match(proto) {
            stub_proto(proto);
            touched.push((index, needle));
        }
        index += 1;
    });
    if touched.is_empty() {
        return Err(LuaPatchError::NoAgidFunction);
    }
    let mut out = script[..prefix_len].to_vec();
    out.extend_from_slice(&LUA_HEADER);
    write_proto(&mut out, &root)?;
    Ok((out, touched))
}

/// Why the Lua-patched pak could not be built.
#[derive(Debug, thiserror::Error)]
pub enum LuaPatchError {
    /// The official pak is not in the game's `assets` folder.
    #[error(
        "the official {OFFICIAL_PAK_NAME} is not at {}: the patched client option must be in the \
         game's Bin64 folder, next to its assets folder (see docs/client-patch.md)",
        .0.display()
    )]
    MissingOfficial(PathBuf),
    /// The pak reader failed.
    #[error(transparent)]
    Pak(#[from] PakError),
    /// A file could not be read.
    #[error("could not read {}: {source}", .path.display())]
    Read {
        /// The file that failed.
        path: PathBuf,
        /// The read error.
        #[source]
        source: io::Error,
    },
    /// A file could not be written.
    #[error("could not write {}: {source}", .path.display())]
    Write {
        /// The file that failed.
        path: PathBuf,
        /// The write error.
        #[source]
        source: io::Error,
    },
    /// The pak's ZIP structure is not what the rewrite needs.
    #[error("{}: {problem}; the client build may have changed", .pak.display())]
    Layout {
        /// The pak.
        pak: PathBuf,
        /// What is wrong.
        problem: String,
    },
    /// The target script is not in the pak exactly once.
    #[error(
        "{}: `{TARGET_ENTRY}` is in the pak {count} times, not once; the client build may have \
         changed",
        .pak.display()
    )]
    TargetCount {
        /// The pak.
        pak: PathBuf,
        /// How many entries have the target name.
        count: usize,
    },
    /// The target script uses a compression method the patch does not expect.
    #[error("{}: `{TARGET_ENTRY}` uses the unexpected method {method}", .pak.display())]
    UnexpectedMethod {
        /// The pak.
        pak: PathBuf,
        /// The method found.
        method: String,
    },
    /// The target script is not a Lua 5.1 binary of the known shape.
    #[error("`{TARGET_ENTRY}` is not a readable Lua 5.1 binary: {0}")]
    Lua(String),
    /// No function of the target script holds a signature string.
    #[error(
        "no Amazon account-link function found in `{TARGET_ENTRY}`; the client build may have \
         changed"
    )]
    NoAgidFunction,
    /// The written copy did not pass verification.
    #[error("verification of the Lua-patched pak {} failed", .0.display())]
    VerifyFailed(PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_formats::pak::PATCHED_PAK_SUFFIX;

    /// The prefix many client scripts have before the Lua signature.
    const AMAZON_PREFIX: [u8; 2] = [0x04, 0x00];
    const OTHER_ENTRY: &str = "lyshineui/other.luac";
    const OTHER_DATA: &[u8] = b"some other entry";
    const ARCHIVE_COMMENT: &[u8] = b"pak comment";
    const TRY_LINE: i32 = 10;
    const MODAL_LINE: i32 = 40;
    const NOOP_LINE: i32 = 70;
    /// A body that is not the early return (`MOVE 0 0`, then `RETURN 0 1`).
    const LONG_BODY: [u32; 2] = [0, EARLY_RETURN_INSTRUCTION];
    const NUMBER_CONSTANT: f64 = 2.5;

    fn proto(line: i32, constants: Vec<LuaConstant>, protos: Vec<LuaProto>) -> LuaProto {
        LuaProto {
            source: if line == 0 {
                b"@landing.lua\0".to_vec()
            } else {
                Vec::new()
            },
            line_defined: line,
            last_line_defined: line + 5,
            upvalue_count: 1,
            parameter_count: 2,
            is_vararg: 0,
            max_stack: 2,
            code: LONG_BODY.to_vec(),
            constants,
            protos,
            lines: vec![line, line + 1],
            locals: vec![(b"self\0".to_vec(), 0, 2)],
            upvalue_names: vec![b"up\0".to_vec()],
        }
    }

    fn string_constant(text: &[u8]) -> LuaConstant {
        LuaConstant::String(text.to_vec())
    }

    /// A root with three children: the gate check, the modal broadcast and one
    /// function that must stay as it is.
    fn fixture_root() -> LuaProto {
        let gate = proto(
            TRY_LINE,
            vec![
                string_constant(b"ConfigProviderEventBus\0"),
                string_constant(b"javelin.enable-agid-account-linking\0"),
                LuaConstant::Boolean(true),
            ],
            Vec::new(),
        );
        let modal = proto(
            MODAL_LINE,
            vec![string_constant(b"Showing AGID account link modal\0")],
            Vec::new(),
        );
        let noop = proto(
            NOOP_LINE,
            vec![
                LuaConstant::Nil,
                LuaConstant::Number(NUMBER_CONSTANT.to_le_bytes()),
                string_constant(b"Unrelated\0"),
            ],
            Vec::new(),
        );
        proto(0, Vec::new(), vec![gate, modal, noop])
    }

    fn fixture_script(root: &LuaProto) -> Vec<u8> {
        let mut out = AMAZON_PREFIX.to_vec();
        out.extend_from_slice(&LUA_HEADER);
        write_proto(&mut out, root).expect("write");
        out
    }

    /// A stored-only pak with `entries` and an archive comment, written with
    /// the module's own record writer.
    fn fixture_pak(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let size = u32::try_from(data.len()).expect("size");
            let record = CentralRecord {
                version_made: 20,
                version_needed: 20,
                flags: 0,
                method: METHOD_STORE,
                mod_time: 0x6000,
                mod_date: 0x5A21,
                crc32: crc32fast::hash(data),
                compressed_size: size,
                uncompressed_size: size,
                disk_start: 0,
                internal_attributes: 0,
                external_attributes: 0,
                local_header_offset: u32::try_from(out.len()).expect("offset"),
                name: name.as_bytes().to_vec(),
                extra: Vec::new(),
                comment: Vec::new(),
            };
            out.extend_from_slice(&record.local_header().expect("header"));
            out.extend_from_slice(data);
            record.write_to(&mut central).expect("record");
        }
        let count = u16::try_from(entries.len()).expect("count");
        let central_offset = u32::try_from(out.len()).expect("offset");
        out.extend_from_slice(&central);
        out.extend_from_slice(&EOCD_SIGNATURE);
        for value in [0u16, 0, count, count] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&u32::try_from(central.len()).expect("len").to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(
            &u16::try_from(ARCHIVE_COMMENT.len())
                .expect("len")
                .to_le_bytes(),
        );
        out.extend_from_slice(ARCHIVE_COMMENT);
        out
    }

    /// A game folder with `Bin64/` and an `assets/` pak holding `entries`.
    fn fixture_game(entries: &[(&str, &[u8])]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin64 = dir.path().join("Bin64");
        let assets = dir.path().join(ASSETS_DIR);
        fs::create_dir_all(&bin64).expect("Bin64");
        fs::create_dir_all(&assets).expect("assets");
        fs::write(assets.join(OFFICIAL_PAK_NAME), fixture_pak(entries)).expect("pak");
        let exe = bin64.join(crate::patch_client::PATCHED_EXE_NAME);
        (dir, exe, assets)
    }

    fn read_entry(pak: &Path, name: &str) -> Vec<u8> {
        let mut archive = PakArchive::open(pak).expect("open");
        let entry = archive
            .entries()
            .expect("entries")
            .into_iter()
            .find(|entry| entry.path == name)
            .expect("entry");
        archive.read(&entry, &KrakenDecompressor).expect("read")
    }

    #[test]
    fn early_return_is_return_0_1() {
        // op 30, A 0, B 1, C 0.
        assert_eq!(EARLY_RETURN_INSTRUCTION, 0x0080_001E);
    }

    #[test]
    fn patched_name_ends_in_the_patched_pak_suffix() {
        assert!(PATCHED_PAK_NAME.ends_with(PATCHED_PAK_SUFFIX));
        assert_eq!(
            PATCHED_PAK_NAME.trim_end_matches(PATCHED_PAK_SUFFIX),
            OFFICIAL_PAK_NAME.trim_end_matches(".pak")
        );
    }

    #[test]
    fn lua_script_round_trips_unchanged() {
        let script = fixture_script(&fixture_root());
        let (prefix_len, root) = parse_lua_script(&script).expect("parse");
        assert_eq!(prefix_len, AMAZON_PREFIX.len());
        let mut out = script[..prefix_len].to_vec();
        out.extend_from_slice(&LUA_HEADER);
        write_proto(&mut out, &root).expect("write");
        assert_eq!(out, script);
    }

    #[test]
    fn patch_stubs_the_two_agid_functions_only() {
        let original = fixture_root();
        let (patched, touched) = patch_lua_script(&fixture_script(&original)).expect("patch");
        assert_eq!(
            touched,
            vec![
                (1, AGID_SIGNATURE_STRINGS[0]),
                (2, AGID_SIGNATURE_STRINGS[1])
            ]
        );
        assert!(patched.starts_with(&AMAZON_PREFIX));
        let (_, root) = parse_lua_script(&patched).expect("parse");
        for (stubbed, line) in [(&root.protos[0], TRY_LINE), (&root.protos[1], MODAL_LINE)] {
            assert_eq!(stubbed.code, [EARLY_RETURN_INSTRUCTION]);
            assert_eq!(stubbed.lines, [line]);
            assert!(stubbed.locals.is_empty());
            assert!(stubbed.upvalue_names.is_empty());
            assert_eq!(stubbed.max_stack, 3, "parameters + 1");
            assert_eq!(stubbed.upvalue_count, 1);
            assert_eq!(stubbed.parameter_count, 2);
        }
        assert_eq!(root.protos[2], original.protos[2]);
        assert_eq!(root.code, original.code);
        assert!(is_patched(&patched).expect("check"));
        assert!(!is_patched(&fixture_script(&original)).expect("check"));
    }

    #[test]
    fn script_without_agid_functions_is_refused() {
        let script = fixture_script(&proto(0, Vec::new(), Vec::new()));
        assert!(matches!(
            patch_lua_script(&script),
            Err(LuaPatchError::NoAgidFunction)
        ));
    }

    #[test]
    fn bad_scripts_are_refused() {
        let good = fixture_script(&fixture_root());
        let mut wrong_header = good.clone();
        wrong_header[AMAZON_PREFIX.len() + 4] = 0x52;
        let mut trailing = good.clone();
        trailing.push(0);
        let truncated = &good[..good.len() - 1];
        for script in [&wrong_header[..], &trailing[..], truncated, b"not lua"] {
            assert!(matches!(
                patch_lua_script(script),
                Err(LuaPatchError::Lua(_))
            ));
        }
    }

    #[test]
    fn ensure_builds_checks_and_then_skips() {
        let script = fixture_script(&fixture_root());
        let (_dir, exe, assets) =
            fixture_game(&[(OTHER_ENTRY, OTHER_DATA), (TARGET_ENTRY, &script)]);
        let official = assets.join(OFFICIAL_PAK_NAME);
        let official_bytes = fs::read(&official).expect("official");

        assert_eq!(
            ensure_lua_patched(&exe).expect("build"),
            PatchOutcome::Built
        );
        let patched = assets.join(PATCHED_PAK_NAME);
        assert_eq!(fs::read(&official).expect("official"), official_bytes);
        assert_eq!(
            fs::read(assets.join(BACKUP_PAK_NAME)).expect("backup"),
            official_bytes
        );
        assert!(is_patched(&read_entry(&patched, TARGET_ENTRY)).expect("check"));
        assert_eq!(read_entry(&patched, OTHER_ENTRY), OTHER_DATA);
        let patched_bytes = fs::read(&patched).expect("patched");
        assert!(patched_bytes.starts_with(&official_bytes[..official_bytes.len() / 2]));
        assert!(patched_bytes.ends_with(ARCHIVE_COMMENT));

        assert_eq!(
            ensure_lua_patched(&exe).expect("skip"),
            PatchOutcome::SkippedByMarker
        );
        // A changed copy is made again.
        fs::write(&patched, b"broken").expect("break");
        assert_eq!(
            ensure_lua_patched(&exe).expect("rebuild"),
            PatchOutcome::Built
        );
        assert!(is_patched(&read_entry(&patched, TARGET_ENTRY)).expect("check"));
    }

    #[test]
    fn ensure_reports_a_missing_official() {
        let (_dir, exe, assets) = fixture_game(&[]);
        fs::remove_file(assets.join(OFFICIAL_PAK_NAME)).expect("remove");
        assert!(matches!(
            ensure_lua_patched(&exe),
            Err(LuaPatchError::MissingOfficial(_))
        ));
    }

    #[test]
    fn missing_target_is_refused_and_writes_nothing() {
        let (_dir, exe, assets) = fixture_game(&[(OTHER_ENTRY, OTHER_DATA)]);
        assert!(matches!(
            ensure_lua_patched(&exe),
            Err(LuaPatchError::TargetCount { count: 0, .. })
        ));
        assert!(!assets.join(PATCHED_PAK_NAME).exists());
        assert!(!assets.join(BACKUP_PAK_NAME).exists());
    }

    #[test]
    fn repeated_target_is_refused() {
        let script = fixture_script(&fixture_root());
        let (_dir, exe, _assets) =
            fixture_game(&[(TARGET_ENTRY, &script), (TARGET_ENTRY, &script)]);
        assert!(matches!(
            ensure_lua_patched(&exe),
            Err(LuaPatchError::TargetCount { count: 2, .. })
        ));
    }

    #[test]
    fn bytes_after_the_end_record_are_refused() {
        let script = fixture_script(&fixture_root());
        let mut pak = fixture_pak(&[(TARGET_ENTRY, &script)]);
        pak.push(0);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(OFFICIAL_PAK_NAME);
        fs::write(&path, pak).expect("pak");
        let mut file = File::open(&path).expect("open");
        assert!(matches!(
            read_layout(&mut file),
            Err(LayoutOrIo::Layout(LayoutError::TrailingBytes))
        ));
    }

    /// The real-client check, run by hand: `NW_CLIENT_ASSETS=<assets> cargo test -p launcher
    /// -- --ignored real_client_pak`. It needs the official build-25810808
    /// `DataStrm-part3.pak` and a `DataStrm-part3.blighted.pak` made by
    /// `scripts/patch-client-lua.py` in that folder, and checks that this port writes the same
    /// bytes. It writes its own copy in the temporary folder (`TMPDIR`), about 1 GB.
    #[test]
    #[ignore = "needs the installed client; set NW_CLIENT_ASSETS"]
    fn real_client_pak_matches_the_python_copy() {
        let assets = PathBuf::from(std::env::var("NW_CLIENT_ASSETS").expect("NW_CLIENT_ASSETS"));
        let dir = tempfile::tempdir().expect("tempdir");
        let ours = dir.path().join(PATCHED_PAK_NAME);
        let touched = build_patched_pak(&assets.join(OFFICIAL_PAK_NAME), &ours).expect("build");
        assert_eq!(touched, AGID_SIGNATURE_STRINGS.len());
        let mut reference = File::open(assets.join(PATCHED_PAK_NAME)).expect("reference");
        let mut copy = File::open(&ours).expect("ours");
        assert_eq!(
            reference.metadata().expect("meta").len(),
            copy.metadata().expect("meta").len()
        );
        const CHUNK: usize = 1 << 20;
        let (mut left, mut right) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
        loop {
            let read = reference.read(&mut left).expect("read");
            if read == 0 {
                break;
            }
            copy.read_exact(&mut right[..read]).expect("read");
            assert!(
                left[..read] == right[..read],
                "the port differs from the Python copy"
            );
        }
    }
}
