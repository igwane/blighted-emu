// SPDX-License-Identifier: GPL-3.0-or-later
//! Makes the patched client copy (`BlightedNewWorld.exe`) that the emulator
//! needs, next to the official `NewWorld.exe`, with no external interpreter.
//! The launcher runs this on Windows and on Linux before each play, so the
//! copy is always current for the installed client.
//!
//! This is the Rust port of the exe-side patches of `scripts/patch-client.py`.
//! It applies the same six changes, and a seventh (the AWS loopback proxy) on
//! Windows only:
//!
//! 1. Certificate bypass. OpenSSL `SSL_CTX_set_verify`'s `verify_mode` write
//!    becomes six `NOP` bytes, so a fresh `SSL_CTX` keeps `verify_mode` 0
//!    (`SSL_VERIFY_NONE`) and checks no certificate.
//! 2. Exit to desktop. The Steam auth manager's `EndSession` vtable slot is
//!    pointed at the Sonic `EndSession`, which runs the quit callback at once.
//! 3. Offline Steam ticket. `GetTicket` calls its ticket handler with an empty
//!    ticket (handle 0, result OK, length 0) instead of waiting for a Steam
//!    callback that never arrives while Steam is offline.
//! 4. Typed chat. The `javelin.social.enable-vpc-restrictions` console
//!    variable's creation default becomes 0, so the privacy gate is off.
//! 5. Amazon account link. The Omni shadow-account check's `MOV AL,1` becomes
//!    `MOV AL,0`, so no account is a shadow account and the Amazon Games iD
//!    pop-up does not open.
//! 6. Amazon account-link gates. The `javelin.enable-agid-account-linking`
//!    bool default becomes 0, and the two cooldown defaults become
//!    `0x7FFFFFFF` seconds, so the Lua gate stays closed as defense in depth.
//! 7. AWS proxy (Windows only). The remote-config (S3), analytics (Kinesis),
//!    analytics-credentials (STS) and news (CMS) clients and the region pinger
//!    are routed through the launcher's loopback proxy with `verifySSL` off.
//!
//! No change alters the file length. Before it patches, the builder checks the
//! official exe's SHA-256 against the build the signatures were derived from
//! (build 25810808) and refuses with a clear message on a mismatch. The Lua
//! pop-up patch (`scripts/patch-client-lua.py`) is not ported: it needs the
//! Linux-only Oodle helper and so stays Python-only.
//!
//! Keep the signatures and offsets here in sync with `scripts/patch-client.py`.
//! The module never changes the client's own-movement correction limits
//! (`scripts/patch-client.py` has no such patch; see CLAUDE.md).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

/// The game build the signatures were derived from.
pub const EXPECTED_BUILD: &str = "25810808";
/// SHA-256 of the official `NewWorld.exe` of [`EXPECTED_BUILD`]
/// (`docs/re/2026-09-16-full-function-sweep.md`, `local-data/re-sweep/LEDGER.md`).
pub const EXPECTED_SHA256: &str =
    "30fe6461f929ba44178376a72f0765dc5da28ccba20e5006a60a229babd74033";

/// The official client the copy is made from. Never modified.
pub const OFFICIAL_EXE_NAME: &str = "NewWorld.exe";
/// The one-time backup of the official client.
pub const BACKUP_EXE_NAME: &str = "NewWorld.exe.orig";
/// The patched copy the launcher starts.
pub const PATCHED_EXE_NAME: &str = "BlightedNewWorld.exe";
/// Marker next to the patched copy: it records the official and patched file
/// facts at the last confirmed build, so an unchanged pair skips the rebuild.
pub const PATCH_MARKER_NAME: &str = ".blighted.patched";

/// A CALL rel32 (opcode plus four offset bytes).
const CALL_LEN: usize = 5;
/// A JMP rel32 (opcode plus four offset bytes).
const JUMP_LEN: usize = 5;
const CALL_OPCODE: u8 = 0xE8;
const JUMP_OPCODE: u8 = 0xE9;
const NOP: u8 = 0x90;
/// A dword: the length of a rel32, an imm32 and a host string chunk.
const DWORD_LEN: usize = 4;
const INT3: u8 = 0xCC;

/// SSL_CTX_set_verify: MOV [RCX+0x158],EDX / MOV [RCX+0x188],R8 / RET.
const CERT_SIGNATURE: &str = "8991580100004c898188010000c3";
/// The leading `verify_mode` write the patch replaces with NOPs.
const CERT_VERIFY_MODE_WRITE_LEN: usize = 6;

/// Sonic auth manager EndSession (build 25810808: FUN_145a8d310). No address in it.
const SONIC_END_SESSION: &str = concat!(
    "48895c2408",
    "4889742418",
    "4889542410",
    "57",
    "4883ec20",
    "488bfa",
    "488bd9",
    "488b02",
    "4c8b4008",
    "488d4a08",
    "41ffd0",
    "c6435801",
    "488b07",
    "4885c0",
    "741f",
    "488b00",
    "4885c0",
    "7410",
    "41b802000000",
    "488d5708",
    "488d4f08",
    "ffd0",
    "48c70700000000",
    "488b5c2430",
    "488b742440",
    "4883c420",
    "5f",
    "c3",
);
/// Steam auth manager EndSession head (build 25810808: FUN_145a8d380).
const STEAM_END_SESSION_HEAD: &str = "48895c24084889542410574883ec20488bfa488bd94883c130";
/// Steam auth manager EndSession tail (after the build-specific CALL offset).
const STEAM_END_SESSION_TAIL: &str = "488b8b280200004885c97407488b01ff5030";

/// The Steam auth manager's ticket handle (HAuthTicket) field.
const TICKET_HANDLE_FIELD: u32 = 0x2F0;
/// The Steam auth manager's ticket length field.
const TICKET_LENGTH_FIELD: u32 = 0x388;
/// k_HAuthTicketInvalid handed to the handler.
const NO_TICKET_HANDLE: u32 = 0;
/// k_EResultOK handed to the handler.
const STEAM_RESULT_OK: u32 = 1;
/// The empty ticket length handed to the handler.
const EMPTY_TICKET_LENGTH: u32 = 0;
/// The response in GetTicket's home space after PUSH RBX / SUB RSP,0x20.
const TICKET_RESPONSE_STACK: u8 = 0x30;
/// GetTicket's epilogue: ADD RSP,0x20 / POP RBX / RET.
const GET_TICKET_EPILOGUE: &str = "4883c4205bc3";
const MOV_DWORD_RBX: &str = "c783";
const MOV_DWORD_RSP8: &str = "c74424";
const LEA_RDX_RSP8: &str = "488d5424";
const MOV_RCX_RBX: &str = "488bcb";

/// Typed chat / AGID console-variable creation: LEA RDX,[name] / LEA RCX,[RBP+var]
/// / CALL / MOV R8B,<default> or MOV R8D,<default> / LEA RDX,[RBP+var].
const LEA_RDX_RIP: &str = "488d15";
const LEA_RCX_RBP: &str = "488d8d";
const LEA_RDX_RBP: &str = "488d95";
const MOV_R8B: &str = "41b0";
const MOV_R8D: &str = "41b8";
/// The length of a RIP-relative LEA (opcode, ModRM, rel32).
const LEA_RIP_LEN: u64 = 7;

const CHAT_RESTRICTION_VARIABLE: &[u8] = b"javelin.social.enable-vpc-restrictions";
const AGID_ENABLE_VARIABLE: &[u8] = b"javelin.enable-agid-account-linking";
const AGID_COOLDOWN_SECS_VARIABLE: &[u8] = b"javelin.agid-link-modal-cooldown-secs";
const AGID_BUTTON_COOLDOWN_VARIABLE: &[u8] = b"javelin.agid-link-modal-button-cooldown";
/// The default a gate variable gets: off, or a cooldown that never elapses.
const DEFAULT_OFF: u8 = 0x00;
/// The largest signed 32-bit integer, about 68 years in seconds.
const COOLDOWN_FOREVER: u32 = 0x7FFF_FFFF;
/// The variable creation's bool default the official client ships (on).
const DEFAULT_ON: u8 = 0x01;

/// Omni shadow-account check (build 25810808: FUN_145a8ef00): returns MOV AL,1
/// when the session is valid and the account type is Shadow.
const SHADOW_HEAD: &str = "40534883ec20488bd9e8";
const SHADOW_MID_A: &str = "85c075103983";
const SHADOW_MID_B: &str = "7508b0";
const SHADOW_TAIL: &str = "4883c4205bc332c04883c4205bc3";
/// The unpatched yes-byte: MOV AL,1.
const SHADOW_YES: u8 = 0x01;
/// The patched yes-byte: MOV AL,0.
const SHADOW_NO: u8 = 0x00;

/// The launcher's loopback proxy host. `aws_proxy.rs` holds the same port.
const AWS_PROXY_HOST: &[u8] = b"127.0.0.1";
const AWS_PROXY_PORT: u32 = 47443;
/// ClientConfiguration field offsets (constructor FUN_147467a40).
const CONFIG_PROXY_HOST: u32 = 0xA0;
const CONFIG_PROXY_HOST_SIZE: u32 = 0xB0;
const CONFIG_PROXY_PORT: u32 = 0xC0;
const CONFIG_VERIFY_SSL: u32 = 0x1B8;
/// The inline buffer of the MSVC std::string proxyHost (capacity 15).
const INLINE_STRING_CAPACITY: usize = 15;
/// The ClientConfiguration constructor head (build 25810808: FUN_147467a40).
const CONFIG_CONSTRUCTOR_HEAD: &str = "48894c24085356574883ec30488bf933f6";
/// The instruction right after the constructor call (a NOP then this).
const CONFIG_CONSTRUCTOR_TAIL: &str = "90c7472001000000";
/// Each AWS client set-up: (name, bytes before the call, the instruction after
/// the NOP replayed in the cave, the bytes after that).
const AWS_CONFIG_SITES: [(&str, &str, &str, &str); 5] = [
    (
        "remote-config proxy",
        "488d4c2450",
        "4488bc24ac000000",
        "488b15",
    ),
    ("analytics proxy", "488d4df0", "c6454c00", "c7451001000000"),
    (
        "analytics credentials proxy",
        "488d4d10",
        "c6456c00",
        "488d442430",
    ),
    ("news proxy", "488d4df0", "c6454c00", "488d55f0"),
    (
        "region ping proxy",
        "488d4c2430",
        "8bc53886e8010000",
        "0f95c0",
    ),
];
/// The S3 set-up's verifySSL write after the constructor; the patch zeroes its immediate.
const S3_VERIFY_SSL_WRITE: &str = "c684240802000001c744247001000000";
const S3_VERIFY_SSL_IMMEDIATE: usize = 7;
/// Code caves go in the first run of INT3 padding this long in a code section.
const CAVE_RUN_MIN: usize = 256;
const CAVE_SLOT: usize = 0x50;
const CAVE_ALIGN: u64 = 16;
/// Field writes through RAX.
const MOV_DWORD_RAX: &str = "c780";
const MOV_QWORD_RAX: &str = "48c780";
const MOV_BYTE_RAX: &str = "c680";

/// PE layout.
const PE_OFFSET_FIELD: usize = 0x3C;
const FILE_HEADER_LEN: usize = 24;
const SECTION_COUNT_FIELD: usize = 6;
const OPTIONAL_HEADER_SIZE_FIELD: usize = 20;
const IMAGE_BASE_FIELD: usize = 24;
const SECTION_HEADER_LEN: usize = 40;
const SECTION_FIELDS_OFFSET: usize = 8;
const SECTION_CHARACTERISTICS_OFFSET: usize = 36;
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// One edit: a name for logs, a file offset, and the replacement bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Edit {
    name: String,
    offset: usize,
    bytes: Vec<u8>,
}

/// Decode a contiguous hex signature string. The strings are module constants,
/// so a bad one is a programming error.
fn hx(text: &str) -> Vec<u8> {
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    hex::decode(clean).expect("a signature constant is valid hex")
}

/// A token of a byte-signature pattern.
#[derive(Debug, Clone)]
enum Tok {
    /// Fixed bytes that must match.
    Bytes(Vec<u8>),
    /// A run of this many bytes of any value (a wildcard, e.g. a rel32).
    Wild(usize),
    /// A run of this many bytes captured under a name.
    Cap(&'static str, usize),
    /// A run equal in length and value to an earlier capture of this name.
    Back(&'static str),
    /// A zero-width position recorded under a name.
    Mark(&'static str),
}

/// A pattern match: its span plus its captures and marks (all file offsets).
#[derive(Debug, Clone)]
struct Found {
    start: usize,
    caps: HashMap<&'static str, (usize, usize)>,
    marks: HashMap<&'static str, usize>,
}

impl Found {
    fn cap(&self, name: &str) -> (usize, usize) {
        self.caps[name]
    }
}

/// Try to match `toks` against `data` starting at `start`.
fn match_at(data: &[u8], toks: &[Tok], start: usize) -> Option<Found> {
    let mut cursor = start;
    let mut caps: HashMap<&'static str, (usize, usize)> = HashMap::new();
    let mut marks: HashMap<&'static str, usize> = HashMap::new();
    for tok in toks {
        match tok {
            Tok::Bytes(bytes) => {
                let end = cursor.checked_add(bytes.len())?;
                if data.get(cursor..end)? != bytes.as_slice() {
                    return None;
                }
                cursor = end;
            }
            Tok::Wild(len) => {
                cursor = cursor.checked_add(*len)?;
                if cursor > data.len() {
                    return None;
                }
            }
            Tok::Cap(name, len) => {
                let end = cursor.checked_add(*len)?;
                if end > data.len() {
                    return None;
                }
                caps.insert(name, (cursor, *len));
                cursor = end;
            }
            Tok::Back(name) => {
                let (off, len) = *caps.get(name)?;
                let end = cursor.checked_add(len)?;
                if data.get(cursor..end)? != data.get(off..off + len)? {
                    return None;
                }
                cursor = end;
            }
            Tok::Mark(name) => {
                marks.insert(name, cursor);
            }
        }
    }
    Some(Found { start, caps, marks })
}

/// Every match of `toks` in `data`. Patterns begin with a `Bytes` token, which
/// anchors the scan on its first byte.
fn find_all(data: &[u8], toks: &[Tok]) -> Vec<Found> {
    let anchor = match toks.first() {
        Some(Tok::Bytes(bytes)) if !bytes.is_empty() => bytes.clone(),
        _ => return scan_every(data, toks),
    };
    let first = anchor[0];
    let mut found = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = data[cursor..].iter().position(|&byte| byte == first) {
        let at = cursor + relative;
        if data[at..].starts_with(&anchor)
            && let Some(hit) = match_at(data, toks, at)
        {
            found.push(hit);
        }
        cursor = at + 1;
        if cursor > data.len() {
            break;
        }
    }
    found
}

/// A match scan with no byte anchor (used only if a pattern has no leading
/// fixed bytes, which none of ours do).
fn scan_every(data: &[u8], toks: &[Tok]) -> Vec<Found> {
    (0..data.len())
        .filter_map(|at| match_at(data, toks, at))
        .collect()
}

/// The single match of `toks`, or an error naming `what`.
fn find_unique(data: &[u8], toks: &[Tok], what: &str) -> Result<Found, PatchError> {
    let mut matches = find_all(data, toks);
    match matches.len() {
        0 => Err(PatchError::SignatureMissing(what.to_owned())),
        1 => Ok(matches.remove(0)),
        count => Err(PatchError::SignatureRepeated {
            what: what.to_owned(),
            count,
        }),
    }
}

/// The single offset of the fixed byte string `needle`, or an error naming `what`.
fn find_bytes(data: &[u8], needle: &[u8], what: &str) -> Result<usize, PatchError> {
    Ok(find_unique(data, &[Tok::Bytes(needle.to_vec())], what)?.start)
}

/// One PE section's loaded facts.
#[derive(Debug, Clone, Copy)]
struct Section {
    /// Image base plus the section's RVA.
    address: u64,
    raw_start: usize,
    raw_size: usize,
    virtual_size: usize,
    characteristics: u32,
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..at + 2)
        .map(|b| u16::from_le_bytes(b.try_into().unwrap()))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn read_u64(data: &[u8], at: usize) -> Option<u64> {
    data.get(at..at + 8)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

fn read_i32(data: &[u8], at: usize) -> Option<i32> {
    data.get(at..at + 4)
        .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
}

/// Every section's loaded facts, or an error for a file that is not a readable PE.
fn sections(data: &[u8]) -> Result<Vec<Section>, PatchError> {
    (|| {
        let pe = read_u32(data, PE_OFFSET_FIELD)? as usize;
        let count = read_u16(data, pe + SECTION_COUNT_FIELD)? as usize;
        let optional = read_u16(data, pe + OPTIONAL_HEADER_SIZE_FIELD)? as usize;
        let image_base = read_u64(data, pe + FILE_HEADER_LEN + IMAGE_BASE_FIELD)?;
        let header = pe + FILE_HEADER_LEN + optional;
        let mut table = Vec::with_capacity(count);
        for index in 0..count {
            let entry = header + index * SECTION_HEADER_LEN;
            let fields = entry + SECTION_FIELDS_OFFSET;
            let virtual_size = read_u32(data, fields)? as usize;
            let rva = read_u32(data, fields + 4)? as u64;
            let raw_size = read_u32(data, fields + 8)? as usize;
            let raw_start = read_u32(data, fields + 12)? as usize;
            let characteristics = read_u32(data, entry + SECTION_CHARACTERISTICS_OFFSET)?;
            table.push(Section {
                address: image_base + rva,
                raw_start,
                raw_size,
                virtual_size,
                characteristics,
            });
        }
        Some(table)
    })()
    .ok_or(PatchError::NotAPeFile)
}

/// The virtual address of a file offset in the PE image.
fn virtual_address(data: &[u8], file_offset: usize) -> Result<u64, PatchError> {
    for section in sections(data)? {
        if section.raw_start <= file_offset && file_offset < section.raw_start + section.raw_size {
            return Ok(section.address + (file_offset - section.raw_start) as u64);
        }
    }
    Err(PatchError::OffsetNotInSection(file_offset))
}

/// The virtual address a CALL rel32 at file offset `call` goes to.
fn call_target(data: &[u8], call: usize) -> Result<u64, PatchError> {
    let rel = read_i32(data, call + 1).ok_or(PatchError::NotAPeFile)?;
    let base = virtual_address(data, call)? as i64 + CALL_LEN as i64 + rel as i64;
    Ok(base as u64)
}

/// The rel32 of a `length`-byte instruction at `source` that goes to `target`.
fn rel32(source: u64, length: usize, target: u64) -> [u8; 4] {
    (((target as i64) - (source as i64 + length as i64)) as i32).to_le_bytes()
}

/// File offset of the first aligned byte of the first INT3 run of at least
/// `CAVE_RUN_MIN` bytes in a loaded code section with room for every cave.
fn cave_start(data: &[u8]) -> Result<usize, PatchError> {
    let need = CAVE_SLOT * AWS_CONFIG_SITES.len();
    for section in sections(data)? {
        if section.characteristics & IMAGE_SCN_MEM_EXECUTE == 0 {
            continue;
        }
        let end = section.raw_start + section.raw_size.min(section.virtual_size);
        let mut run = section.raw_start;
        while run < end {
            if data[run] != INT3 {
                run += 1;
                continue;
            }
            let mut stop = run;
            while stop < end && data[stop] == INT3 {
                stop += 1;
            }
            if stop - run >= CAVE_RUN_MIN {
                let run_va = section.address + (run - section.raw_start) as u64;
                let pad = ((CAVE_ALIGN - run_va % CAVE_ALIGN) % CAVE_ALIGN) as usize;
                let start = run + pad;
                if stop >= start && stop - start >= need {
                    return Ok(start);
                }
            }
            run = stop;
        }
    }
    Err(PatchError::NoCave)
}

/// The bool or int32 console-variable creation pattern.
fn creation_pattern(int32: bool) -> Vec<Tok> {
    vec![
        Tok::Bytes(hx(LEA_RDX_RIP)),
        Tok::Cap("name", 4),
        Tok::Bytes(hx(LEA_RCX_RBP)),
        Tok::Cap("variable", 4),
        Tok::Bytes(vec![CALL_OPCODE]),
        Tok::Wild(4),
        Tok::Bytes(hx(if int32 { MOV_R8D } else { MOV_R8B })),
        Tok::Cap("default", if int32 { 4 } else { 1 }),
        Tok::Bytes(hx(LEA_RDX_RBP)),
        Tok::Back("variable"),
    ]
}

/// File offset of the default immediate of the one creation of `variable`: the
/// match whose name LEA resolves to the variable name's single copy in `.rdata`.
/// A bool creation must carry the on default the official client ships.
fn default_site(
    data: &[u8],
    variable: &[u8],
    int32: bool,
    what: &str,
) -> Result<usize, PatchError> {
    let mut needle = vec![0u8];
    needle.extend_from_slice(variable);
    needle.push(0);
    let name_offset = find_bytes(data, &needle, &format!("{what} name"))? + 1;
    let name_va = virtual_address(data, name_offset)?;
    let pattern = creation_pattern(int32);
    let mut sites = Vec::new();
    for found in find_all(data, &pattern) {
        let (default_offset, _) = found.cap("default");
        if !int32 && data[default_offset] != DEFAULT_ON {
            continue;
        }
        let (name_cap, _) = found.cap("name");
        let rel = read_i32(data, name_cap).ok_or(PatchError::NotAPeFile)?;
        let resolved = virtual_address(data, found.start)? as i64 + LEA_RIP_LEN as i64 + rel as i64;
        if resolved as u64 == name_va {
            sites.push(default_offset);
        }
    }
    match sites.len() {
        1 => Ok(sites[0]),
        count => Err(PatchError::SignatureRepeated {
            what: format!("{what} site"),
            count,
        }),
    }
}

/// The certificate-bypass edit: the verify-mode write becomes NOPs.
fn plan_certificate(data: &[u8]) -> Result<Edit, PatchError> {
    let site = find_bytes(data, &hx(CERT_SIGNATURE), "certificate-verify")?;
    Ok(Edit {
        name: "certificate bypass".to_owned(),
        offset: site,
        bytes: vec![NOP; CERT_VERIFY_MODE_WRITE_LEN],
    })
}

/// The exit-to-desktop edit: the Steam EndSession vtable slot points at Sonic's.
fn plan_exit_to_desktop(data: &[u8]) -> Result<Edit, PatchError> {
    let sonic = virtual_address(
        data,
        find_bytes(data, &hx(SONIC_END_SESSION), "Sonic EndSession")?,
    )?;
    let steam_pattern = vec![
        Tok::Bytes(hx(STEAM_END_SESSION_HEAD)),
        Tok::Bytes(vec![CALL_OPCODE]),
        Tok::Wild(4),
        Tok::Bytes(hx(STEAM_END_SESSION_TAIL)),
    ];
    let steam = virtual_address(
        data,
        find_unique(data, &steam_pattern, "Steam EndSession")?.start,
    )?;
    let slot = find_bytes(data, &steam.to_le_bytes(), "Steam EndSession vtable slot")?;
    Ok(Edit {
        name: "exit to desktop".to_owned(),
        offset: slot,
        bytes: sonic.to_le_bytes().to_vec(),
    })
}

/// The GetTicket pattern, marking the request region the patch replaces.
fn get_ticket_pattern() -> Vec<Tok> {
    let handle = TICKET_HANDLE_FIELD.to_le_bytes();
    let mut body = Vec::new();
    body.push(Tok::Mark("request_start"));
    let mut after_log = hx("83bb");
    after_log.extend_from_slice(&handle);
    after_log.extend_from_slice(&hx("00743d488d0d"));
    body.push(Tok::Bytes(after_log));
    body.push(Tok::Wild(4));
    body.push(Tok::Bytes(hx("ff15")));
    body.push(Tok::Wild(4));
    let mut read_handle = hx("8b93");
    read_handle.extend_from_slice(&handle);
    read_handle.extend_from_slice(&hx(
        "488b08488b01ff9088000000488d8b8c03000033d241b8000a0000e8",
    ));
    body.push(Tok::Bytes(read_handle));
    body.push(Tok::Wild(4));
    let mut clear_length = hx("c783");
    clear_length.extend_from_slice(&TICKET_LENGTH_FIELD.to_le_bytes());
    clear_length.extend_from_slice(&EMPTY_TICKET_LENGTH.to_le_bytes());
    clear_length.extend_from_slice(&hx("488d0d"));
    body.push(Tok::Bytes(clear_length));
    body.push(Tok::Wild(4));
    body.push(Tok::Bytes(hx("ff15")));
    body.push(Tok::Wild(4));
    let mut tail = hx("33d2488b08488b01ff50708983");
    tail.extend_from_slice(&handle);
    tail.extend_from_slice(&hx(GET_TICKET_EPILOGUE));
    body.push(Tok::Bytes(tail));
    body.push(Tok::Mark("request_end"));

    let mut toks = vec![
        Tok::Bytes(hx("40534883ec20488bd9c681e802000001488d0d")),
        Tok::Wild(4),
        Tok::Bytes(hx("488d15")),
        Tok::Wild(4),
        Tok::Bytes(vec![CALL_OPCODE]),
        Tok::Wild(4),
    ];
    toks.extend(body);
    toks
}

/// The OnAuthSessionTicket handler pattern (its start is the handler address).
fn on_auth_pattern() -> Vec<Tok> {
    let mut tail = hx("443bb3");
    tail.extend_from_slice(&TICKET_HANDLE_FIELD.to_le_bytes());
    tail.extend_from_slice(&hx("7411"));
    vec![
        Tok::Bytes(hx(concat!(
            "48895c2410",
            "4889742418",
            "48897c2420",
            "55",
            "4154",
            "4155",
            "4156",
            "4157",
            "488dac2450faffff",
            "4881ecb0060000",
            "488bf2",
            "488bd9",
            "4533ff",
            "4489bde0050000",
            "448b32",
            "8b7a04",
            "4488bde0050000",
            "488d05",
        ))),
        Tok::Wild(4),
        Tok::Bytes(hx("488944244044897c24480f28442440660f7f4424504c8d05")),
        Tok::Wild(4),
        Tok::Bytes(hx("488d542450488d8de0050000e8")),
        Tok::Wild(4),
        Tok::Bytes(hx("b8020000004438bde00500000f45f8488d0d")),
        Tok::Wild(4),
        Tok::Bytes(tail),
    ]
}

/// The offline Steam ticket edit: GetTicket hands an empty ticket to its handler.
fn plan_offline_ticket(data: &[u8]) -> Result<Edit, PatchError> {
    let request = find_unique(data, &get_ticket_pattern(), "Steam GetTicket")?;
    let handler = virtual_address(
        data,
        find_unique(data, &on_auth_pattern(), "Steam OnAuthSessionTicket")?.start,
    )?;
    let site = request.marks["request_start"];
    let length = request.marks["request_end"] - site;

    let mut code = hx(MOV_DWORD_RBX);
    code.extend_from_slice(&TICKET_HANDLE_FIELD.to_le_bytes());
    code.extend_from_slice(&NO_TICKET_HANDLE.to_le_bytes());
    for (index, value) in [NO_TICKET_HANDLE, STEAM_RESULT_OK, EMPTY_TICKET_LENGTH]
        .into_iter()
        .enumerate()
    {
        code.extend_from_slice(&hx(MOV_DWORD_RSP8));
        code.push(TICKET_RESPONSE_STACK + (index * DWORD_LEN) as u8);
        code.extend_from_slice(&value.to_le_bytes());
    }
    code.extend_from_slice(&hx(LEA_RDX_RSP8));
    code.push(TICKET_RESPONSE_STACK);
    code.extend_from_slice(&hx(MOV_RCX_RBX));
    let call = virtual_address(data, site)? + code.len() as u64;
    code.push(CALL_OPCODE);
    code.extend_from_slice(&rel32(call, CALL_LEN, handler));
    code.extend_from_slice(&hx(GET_TICKET_EPILOGUE));
    if code.len() > length {
        return Err(PatchError::CodeTooLarge("offline Steam ticket"));
    }
    code.resize(length, INT3);
    Ok(Edit {
        name: "offline Steam ticket".to_owned(),
        offset: site,
        bytes: code,
    })
}

/// The typed-chat edit: the privacy variable's default becomes 0.
fn plan_typed_chat(data: &[u8]) -> Result<Edit, PatchError> {
    let site = default_site(data, CHAT_RESTRICTION_VARIABLE, false, "chat restriction")?;
    Ok(Edit {
        name: "typed chat".to_owned(),
        offset: site,
        bytes: vec![DEFAULT_OFF],
    })
}

/// The Amazon account-link edit: the shadow-account check answers 0.
fn plan_account_link(data: &[u8]) -> Result<Edit, PatchError> {
    let pattern = vec![
        Tok::Bytes(hx(SHADOW_HEAD)),
        Tok::Wild(4),
        Tok::Bytes(hx(SHADOW_MID_A)),
        Tok::Wild(4),
        Tok::Bytes(hx(SHADOW_MID_B)),
        Tok::Cap("yes", 1),
        Tok::Bytes(hx(SHADOW_TAIL)),
    ];
    let mut sites = Vec::new();
    for found in find_all(data, &pattern) {
        let (yes, _) = found.cap("yes");
        if data[yes] == SHADOW_YES {
            sites.push(yes);
        }
    }
    match sites.len() {
        1 => Ok(Edit {
            name: "account link".to_owned(),
            offset: sites[0],
            bytes: vec![SHADOW_NO],
        }),
        count => Err(PatchError::SignatureRepeated {
            what: "shadow account check".to_owned(),
            count,
        }),
    }
}

/// The Amazon account-link gate edits: the enable bool off, the two cooldowns forever.
fn plan_account_link_gates(data: &[u8]) -> Result<Vec<Edit>, PatchError> {
    let enable = default_site(data, AGID_ENABLE_VARIABLE, false, "AGID link enable")?;
    let secs = default_site(
        data,
        AGID_COOLDOWN_SECS_VARIABLE,
        true,
        "AGID link cooldown secs",
    )?;
    let button = default_site(
        data,
        AGID_BUTTON_COOLDOWN_VARIABLE,
        true,
        "AGID link button cooldown",
    )?;
    Ok(vec![
        Edit {
            name: "account link enable".to_owned(),
            offset: enable,
            bytes: vec![DEFAULT_OFF],
        },
        Edit {
            name: "account link cooldown secs".to_owned(),
            offset: secs,
            bytes: COOLDOWN_FOREVER.to_le_bytes().to_vec(),
        },
        Edit {
            name: "account link button cooldown".to_owned(),
            offset: button,
            bytes: COOLDOWN_FOREVER.to_le_bytes().to_vec(),
        },
    ])
}

/// Code at VA `cave`, entered by a jump right after a ClientConfiguration
/// constructor call (the config in RAX): sets the proxy host, port and
/// verifySSL = false, runs `replayed`, and jumps to VA `resume`.
fn config_cave(cave: u64, replayed: &[u8], resume: u64) -> Result<Vec<u8>, PatchError> {
    let mut host = AWS_PROXY_HOST.to_vec();
    host.push(0);
    while !host.len().is_multiple_of(DWORD_LEN) {
        host.push(0);
    }
    let mut code = Vec::new();
    for index in (0..host.len()).step_by(DWORD_LEN) {
        code.extend_from_slice(&hx(MOV_DWORD_RAX));
        code.extend_from_slice(&(CONFIG_PROXY_HOST + index as u32).to_le_bytes());
        code.extend_from_slice(&host[index..index + DWORD_LEN]);
    }
    code.extend_from_slice(&hx(MOV_QWORD_RAX));
    code.extend_from_slice(&CONFIG_PROXY_HOST_SIZE.to_le_bytes());
    code.extend_from_slice(&(AWS_PROXY_HOST.len() as u32).to_le_bytes());
    code.extend_from_slice(&hx(MOV_DWORD_RAX));
    code.extend_from_slice(&CONFIG_PROXY_PORT.to_le_bytes());
    code.extend_from_slice(&AWS_PROXY_PORT.to_le_bytes());
    code.extend_from_slice(&hx(MOV_BYTE_RAX));
    code.extend_from_slice(&CONFIG_VERIFY_SSL.to_le_bytes());
    code.push(DEFAULT_OFF);
    code.extend_from_slice(replayed);
    let jump_source = cave + code.len() as u64;
    code.push(JUMP_OPCODE);
    code.extend_from_slice(&rel32(jump_source, JUMP_LEN, resume));
    if code.len() > CAVE_SLOT {
        return Err(PatchError::CodeTooLarge("AWS proxy code cave"));
    }
    Ok(code)
}

/// The AWS proxy edits: send the S3, Kinesis, STS, news and region ping clients
/// through the launcher's loopback proxy with verifySSL off.
fn plan_aws_proxy(data: &[u8]) -> Result<Vec<Edit>, PatchError> {
    if AWS_PROXY_HOST.len() > INLINE_STRING_CAPACITY {
        return Err(PatchError::CodeTooLarge("AWS proxy host"));
    }
    let constructor_pattern = vec![
        Tok::Bytes(hx(CONFIG_CONSTRUCTOR_HEAD)),
        Tok::Bytes(vec![CALL_OPCODE]),
        Tok::Wild(4),
        Tok::Bytes(hx(CONFIG_CONSTRUCTOR_TAIL)),
    ];
    let constructor = virtual_address(
        data,
        find_unique(data, &constructor_pattern, "ClientConfiguration")?.start,
    )?;
    let mut edits = Vec::new();
    let mut cave = cave_start(data)?;
    for (name, lead_hex, replayed_hex, trail_hex) in AWS_CONFIG_SITES {
        let lead = hx(lead_hex);
        let replayed = hx(replayed_hex);
        let mut after = vec![NOP];
        after.extend_from_slice(&replayed);
        after.extend_from_slice(&hx(trail_hex));
        let pattern = vec![
            Tok::Bytes(lead.clone()),
            Tok::Bytes(vec![CALL_OPCODE]),
            Tok::Wild(4),
            Tok::Bytes(after),
        ];
        let mut calls = Vec::new();
        for found in find_all(data, &pattern) {
            let call = found.start + lead.len();
            if call_target(data, call)? == constructor {
                calls.push(call);
            }
        }
        if calls.len() != 1 {
            return Err(PatchError::SignatureRepeated {
                what: name.to_owned(),
                count: calls.len(),
            });
        }
        let site = calls[0] + CALL_LEN;
        let replaced = 1 + replayed.len();
        let site_va = virtual_address(data, site)?;
        let cave_va = virtual_address(data, cave)?;
        let mut jump = vec![JUMP_OPCODE];
        jump.extend_from_slice(&rel32(site_va, JUMP_LEN, cave_va));
        jump.resize(replaced, NOP);
        edits.push(Edit {
            name: name.to_owned(),
            offset: site,
            bytes: jump,
        });
        edits.push(Edit {
            name: format!("{name} cave"),
            offset: cave,
            bytes: config_cave(cave_va, &replayed, site_va + replaced as u64)?,
        });
        cave += CAVE_SLOT;
    }
    let verify = find_bytes(data, &hx(S3_VERIFY_SSL_WRITE), "remote-config verifySSL")?;
    edits.push(Edit {
        name: "remote-config verifySSL".to_owned(),
        offset: verify + S3_VERIFY_SSL_IMMEDIATE,
        bytes: vec![DEFAULT_OFF],
    });
    Ok(edits)
}

/// Every edit that makes the patched copy from `data`; with `aws_proxy`, the
/// AWS proxy edits too.
fn plan_patches(data: &[u8], aws_proxy: bool) -> Result<Vec<Edit>, PatchError> {
    let mut edits = vec![
        plan_certificate(data)?,
        plan_exit_to_desktop(data)?,
        plan_offline_ticket(data)?,
        plan_typed_chat(data)?,
        plan_account_link(data)?,
    ];
    edits.extend(plan_account_link_gates(data)?);
    if aws_proxy {
        edits.extend(plan_aws_proxy(data)?);
    }
    Ok(edits)
}

/// Apply `edits` to a copy of `data`.
fn apply_edits(data: &[u8], edits: &[Edit]) -> Vec<u8> {
    let mut buffer = data.to_vec();
    for edit in edits {
        buffer[edit.offset..edit.offset + edit.bytes.len()].copy_from_slice(&edit.bytes);
    }
    buffer
}

/// Whether `patched` is `original` with every planned edit.
fn is_patched(original: &[u8], patched: &[u8], aws_proxy: bool) -> Result<bool, PatchError> {
    if patched.len() != original.len() {
        return Ok(false);
    }
    for edit in plan_patches(original, aws_proxy)? {
        let end = edit.offset + edit.bytes.len();
        if patched.get(edit.offset..end) != Some(edit.bytes.as_slice()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Refuse an official exe whose SHA-256 is not the expected build's.
fn verify_build(data: &[u8], expected: &str) -> Result<(), PatchError> {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hex::encode(hasher.finalize());
    if digest == expected {
        Ok(())
    } else {
        Err(PatchError::WrongBuild { actual: digest })
    }
}

/// What a patch pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchOutcome {
    /// The marker said the official and patched pair were unchanged; nothing read.
    SkippedByMarker,
    /// The patched copy was written (or rewritten) from the official exe.
    Built,
}

/// Make sure the patched copy next to `patched` is current for its sibling
/// `NewWorld.exe`. Builds or rebuilds it when missing or stale; skips the work
/// when a marker shows both files are unchanged since the last build. On
/// Windows the AWS loopback-proxy edits are included; on Linux they are not
/// (the launcher's private hosts file carries those names there).
pub fn ensure_patched(patched: &Path) -> Result<PatchOutcome, PatchError> {
    let official = patched.with_file_name(OFFICIAL_EXE_NAME);
    if !official.is_file() {
        return Err(PatchError::MissingOfficial(official));
    }
    let aws_proxy = cfg!(windows);
    let marker = patched.with_file_name(PATCH_MARKER_NAME);
    let official_now = FileFacts::of(&official);
    let patched_now = patched.is_file().then(|| FileFacts::of(patched)).flatten();
    if let (Some(official_now), Some(patched_now), Some(recorded)) =
        (official_now, patched_now, MarkerFacts::read_from(&marker))
        && recorded.matches(official_now, patched_now)
    {
        eprintln!(
            "patch: {} is already built for {} (marker {})",
            patched.display(),
            official.display(),
            marker.display()
        );
        return Ok(PatchOutcome::SkippedByMarker);
    }
    build_patched(&official, patched, aws_proxy)?;
    if let (Some(official_now), Some(patched_now)) =
        (FileFacts::of(&official), FileFacts::of(patched))
        && let Err(error) = (MarkerFacts {
            official: official_now,
            patched: patched_now,
        })
        .write_to(&marker)
    {
        eprintln!(
            "patch: could not write marker {}: {error} (the next launch will rebuild)",
            marker.display()
        );
    }
    Ok(PatchOutcome::Built)
}

/// Read the official exe, check its build, and write the patched copy via a
/// temporary file, keeping a one-time backup of the official exe.
fn build_patched(official: &Path, patched: &Path, aws_proxy: bool) -> Result<(), PatchError> {
    let original = read_all(official)?;
    verify_build(&original, EXPECTED_SHA256)?;
    let edits = plan_patches(&original, aws_proxy)?;
    for edit in &edits {
        eprintln!(
            "patch: {} at file offset 0x{:X} ({} bytes)",
            edit.name,
            edit.offset,
            edit.bytes.len()
        );
    }
    let backup = official.with_file_name(BACKUP_EXE_NAME);
    if !backup.exists() {
        fs::copy(official, &backup).map_err(|source| PatchError::Write {
            path: backup.clone(),
            source,
        })?;
        eprintln!("patch: backup written {}", backup.display());
    }
    let buffer = apply_edits(&original, &edits);
    write_atomic(patched, &buffer)?;
    if !is_patched(&original, &read_all(patched)?, aws_proxy)? {
        return Err(PatchError::VerifyFailed(patched.to_path_buf()));
    }
    eprintln!(
        "patch: wrote {} ({} edits, {} bytes)",
        patched.display(),
        edits.len(),
        buffer.len()
    );
    Ok(())
}

/// A file's length and whole-second modified time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileFacts {
    size: u64,
    mtime_secs: i64,
}

impl FileFacts {
    /// The facts of the file at `path`, or `None` when it cannot be read.
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let mtime = meta.modified().ok()?;
        let mtime_secs = match mtime.duration_since(UNIX_EPOCH) {
            Ok(positive) => i64::try_from(positive.as_secs()).ok()?,
            Err(error) => -i64::try_from(error.duration().as_secs()).ok()?,
        };
        Some(Self {
            size: meta.len(),
            mtime_secs,
        })
    }
}

/// The marker's record of the official and patched files at the last build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MarkerFacts {
    /// The official file the copy was made from.
    pub(crate) official: FileFacts,
    /// The patched copy.
    pub(crate) patched: FileFacts,
}

impl MarkerFacts {
    /// Whether both files are unchanged since the marker was written.
    pub(crate) fn matches(&self, official: FileFacts, patched: FileFacts) -> bool {
        self.official == official && self.patched == patched
    }

    /// Write the marker to `path`.
    pub(crate) fn write_to(&self, path: &Path) -> std::io::Result<()> {
        let mut file = File::create(path)?;
        writeln!(file, "{}", self.official.size)?;
        writeln!(file, "{}", self.official.mtime_secs)?;
        writeln!(file, "{}", self.patched.size)?;
        writeln!(file, "{}", self.patched.mtime_secs)?;
        file.sync_all()
    }

    /// Read the marker at `path`, or `None` when it is missing or invalid.
    pub(crate) fn read_from(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let mut lines = text.lines();
        let official = FileFacts {
            size: lines.next()?.trim().parse().ok()?,
            mtime_secs: lines.next()?.trim().parse().ok()?,
        };
        let patched = FileFacts {
            size: lines.next()?.trim().parse().ok()?,
            mtime_secs: lines.next()?.trim().parse().ok()?,
        };
        Some(Self { official, patched })
    }
}

fn read_all(path: &Path) -> Result<Vec<u8>, PatchError> {
    let mut file = File::open(path).map_err(|source| PatchError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)
        .map_err(|source| PatchError::Read {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(buffer)
}

/// Write `data` to `path` through a temporary file, then rename it into place.
fn write_atomic(path: &Path, data: &[u8]) -> Result<(), PatchError> {
    let temporary = path.with_extension("tmp");
    let write = |temporary: &Path| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(temporary)?;
        file.write_all(data)?;
        file.sync_all()
    };
    write(&temporary).map_err(|source| PatchError::Write {
        path: temporary.clone(),
        source,
    })?;
    fs::rename(&temporary, path).map_err(|source| PatchError::Write {
        path: path.to_path_buf(),
        source,
    })
}

/// Why the patched copy could not be built.
#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    /// The official `NewWorld.exe` is not next to the patched copy.
    #[error(
        "the official {OFFICIAL_EXE_NAME} is not at {}: put the patched client option next to \
         the Steam NewWorld.exe (see docs/client-patch.md)",
        .0.display()
    )]
    MissingOfficial(PathBuf),
    /// The official exe is not the build the signatures were derived from.
    #[error(
        "the client is not build {EXPECTED_BUILD}: its SHA-256 is {actual}, not the expected \
         {EXPECTED_SHA256}. Update the game to build {EXPECTED_BUILD}, or update the patch \
         signatures for the new build (see docs/client-patch.md)"
    )]
    WrongBuild {
        /// The SHA-256 the official exe actually has.
        actual: String,
    },
    /// A file could not be read.
    #[error("could not read {}: {source}", .path.display())]
    Read {
        /// The file that failed.
        path: PathBuf,
        /// The read error.
        #[source]
        source: std::io::Error,
    },
    /// A file could not be written.
    #[error("could not write {}: {source}", .path.display())]
    Write {
        /// The file that failed.
        path: PathBuf,
        /// The write error.
        #[source]
        source: std::io::Error,
    },
    /// The official exe is not a readable PE image.
    #[error("the client is not a readable PE file (see docs/client-patch.md)")]
    NotAPeFile,
    /// A file offset is in no section (a build change).
    #[error("file offset 0x{0:X} is in no section; the client build may have changed")]
    OffsetNotInSection(usize),
    /// A signature was not found (a build change).
    #[error(
        "the {0} signature was not found; the client build may have changed (see docs/client-patch.md)"
    )]
    SignatureMissing(String),
    /// A signature matched more than once, or a wrong number of times.
    #[error("the {what} signature matched {count} times; the client build may have changed")]
    SignatureRepeated {
        /// What was searched for.
        what: String,
        /// How many matches there were.
        count: usize,
    },
    /// No INT3 padding big enough for the AWS proxy code caves.
    #[error("no INT3 padding for the AWS proxy code caves; the client build may have changed")]
    NoCave,
    /// Generated code did not fit the space it replaces.
    #[error("the {0} code is larger than the space it replaces; the client build may have changed")]
    CodeTooLarge(&'static str),
    /// The written copy did not pass verification.
    #[error("verification of the patched copy {} failed", .0.display())]
    VerifyFailed(PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;

    // A minimal PE image with every patch site, modelled on the fixture in
    // scripts/patch-client.test.sh. `.text` is at file 0x200 (RVA 0x1000,
    // 0xA00 bytes); `.rdata` is at file 0xC00 (RVA 0x2000, 0x200 bytes).
    const TEXT_RAW: usize = 0x200;
    const TEXT_SIZE: usize = 0xA00;
    const RDATA_RAW: usize = 0xC00;
    const RDATA_SIZE: usize = 0x200;
    const IMAGE_LEN: usize = RDATA_RAW + RDATA_SIZE;
    const IMAGE_BASE: u64 = 0x1_4000_0000;

    const SIG_OFFSET: usize = 0x200;
    const SONIC_OFFSET: usize = 0x220;
    const STEAM_OFFSET: usize = 0x2A0;
    const CTOR_OFFSET: usize = 0x300;
    const S3_OFFSET: usize = 0x340;
    const KINESIS_OFFSET: usize = 0x380;
    const STS_OFFSET: usize = 0x3C0;
    const S3_VERIFY_OFFSET: usize = 0x400;
    const SHADOW_OFFSET: usize = 0x410;
    const CHAT_SITE_OFFSET: usize = 0x440;
    const NEWS_OFFSET: usize = 0x480;
    const PING_OFFSET: usize = 0x4C0;
    const CAVE_OFFSET: usize = 0x500;
    const HANDLER_OFFSET: usize = 0x6A0;
    const GET_TICKET_OFFSET: usize = 0x750;
    const AGID_ENABLE_SITE: usize = 0x900;
    const AGID_SECS_SITE: usize = 0x940;
    const AGID_BUTTON_SITE: usize = 0x980;
    const SLOT_OFFSET: usize = RDATA_RAW + 0x10;
    const CHAT_NAME_OFFSET: usize = 0xC40;
    const AGID_ENABLE_NAME_OFFSET: usize = 0xC80;
    const AGID_SECS_NAME_OFFSET: usize = 0xCB0;
    const AGID_BUTTON_NAME_OFFSET: usize = 0xCE0;

    fn put(image: &mut [u8], offset: usize, bytes: &[u8]) {
        image[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    fn text_va(offset: usize) -> u64 {
        IMAGE_BASE + 0x1000 + (offset - TEXT_RAW) as u64
    }

    fn rdata_va(offset: usize) -> u64 {
        IMAGE_BASE + 0x2000 + (offset - RDATA_RAW) as u64
    }

    fn put_creation(
        image: &mut [u8],
        site: usize,
        name: &[u8],
        name_offset: usize,
        int32: bool,
        default: &[u8],
    ) {
        put(image, name_offset, name);
        image[name_offset + name.len()] = 0;
        image[name_offset - 1] = 0;
        let name_rel = rel32(text_va(site), 7, rdata_va(name_offset));
        let mut code = hx(LEA_RDX_RIP);
        code.extend_from_slice(&name_rel);
        code.extend_from_slice(&hx(LEA_RCX_RBP));
        code.extend_from_slice(&[0x20, 0x10, 0x00, 0x00]); // [RBP+0x1020]
        code.push(CALL_OPCODE);
        code.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        code.extend_from_slice(&hx(if int32 { MOV_R8D } else { MOV_R8B }));
        code.extend_from_slice(default);
        code.extend_from_slice(&hx(LEA_RDX_RBP));
        code.extend_from_slice(&[0x20, 0x10, 0x00, 0x00]);
        put(image, site, &code);
    }

    /// Build the fixture. With `proxy`, the INT3 cave region and the AWS client
    /// set-ups are filled; the Steam GetTicket and handler are always present.
    fn fixture(proxy: bool) -> Vec<u8> {
        let mut image = vec![0u8; IMAGE_LEN];
        image[0] = b'M';
        image[1] = b'Z';
        put(&mut image, PE_OFFSET_FIELD, &0x40u32.to_le_bytes());
        put(&mut image, 0x40, b"PE\0\0");
        put(&mut image, 0x44, &0x8664u16.to_le_bytes());
        put(&mut image, 0x46, &2u16.to_le_bytes());
        put(
            &mut image,
            0x40 + OPTIONAL_HEADER_SIZE_FIELD,
            &0xF0u16.to_le_bytes(),
        );
        put(&mut image, 0x40 + FILE_HEADER_LEN, &0x20Bu16.to_le_bytes());
        put(
            &mut image,
            0x40 + FILE_HEADER_LEN + IMAGE_BASE_FIELD,
            &IMAGE_BASE.to_le_bytes(),
        );
        let table = 0x40 + FILE_HEADER_LEN + 0xF0;
        let sections: [(&[u8], u32, usize, usize, u32); 2] = [
            (b".text", 0x1000, TEXT_SIZE, TEXT_RAW, 0x6000_0020),
            (b".rdata", 0x2000, RDATA_SIZE, RDATA_RAW, 0x4000_0040),
        ];
        for (index, (name, rva, size, raw, flags)) in sections.iter().enumerate() {
            let entry = table + index * SECTION_HEADER_LEN;
            put(&mut image, entry, name);
            put(
                &mut image,
                entry + SECTION_FIELDS_OFFSET,
                &(*size as u32).to_le_bytes(),
            );
            put(
                &mut image,
                entry + SECTION_FIELDS_OFFSET + 4,
                &rva.to_le_bytes(),
            );
            put(
                &mut image,
                entry + SECTION_FIELDS_OFFSET + 8,
                &(*size as u32).to_le_bytes(),
            );
            put(
                &mut image,
                entry + SECTION_FIELDS_OFFSET + 12,
                &(*raw as u32).to_le_bytes(),
            );
            put(
                &mut image,
                entry + SECTION_CHARACTERISTICS_OFFSET,
                &flags.to_le_bytes(),
            );
        }

        put(&mut image, SIG_OFFSET, &hx(CERT_SIGNATURE));
        put(&mut image, SONIC_OFFSET, &hx(SONIC_END_SESSION));
        let mut steam = hx(STEAM_END_SESSION_HEAD);
        steam.push(CALL_OPCODE);
        steam.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        steam.extend_from_slice(&hx(STEAM_END_SESSION_TAIL));
        put(&mut image, STEAM_OFFSET, &steam);
        put(
            &mut image,
            SLOT_OFFSET,
            &text_va(STEAM_OFFSET).to_le_bytes(),
        );

        // Shadow account check (yes-byte 1).
        let mut shadow = hx(SHADOW_HEAD);
        shadow.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        shadow.extend_from_slice(&hx(SHADOW_MID_A));
        shadow.extend_from_slice(&[0x5C, 0x02, 0x00, 0x00]);
        shadow.extend_from_slice(&hx(SHADOW_MID_B));
        shadow.push(SHADOW_YES);
        shadow.extend_from_slice(&hx(SHADOW_TAIL));
        put(&mut image, SHADOW_OFFSET, &shadow);

        put_creation(
            &mut image,
            CHAT_SITE_OFFSET,
            CHAT_RESTRICTION_VARIABLE,
            CHAT_NAME_OFFSET,
            false,
            &[DEFAULT_ON],
        );
        put_creation(
            &mut image,
            AGID_ENABLE_SITE,
            AGID_ENABLE_VARIABLE,
            AGID_ENABLE_NAME_OFFSET,
            false,
            &[DEFAULT_ON],
        );
        put_creation(
            &mut image,
            AGID_SECS_SITE,
            AGID_COOLDOWN_SECS_VARIABLE,
            AGID_SECS_NAME_OFFSET,
            true,
            &0x0002_A300u32.to_le_bytes(),
        );
        put_creation(
            &mut image,
            AGID_BUTTON_SITE,
            AGID_BUTTON_COOLDOWN_VARIABLE,
            AGID_BUTTON_NAME_OFFSET,
            true,
            &0x14u32.to_le_bytes(),
        );

        if proxy {
            for byte in image.iter_mut().take(0x800).skip(CAVE_OFFSET) {
                *byte = INT3;
            }
            put(&mut image, CTOR_OFFSET, &ctor_bytes());
            for (offset, lead, replayed, trail) in [
                (S3_OFFSET, "488d4c2450", "4488bc24ac000000", "488b15"),
                (KINESIS_OFFSET, "488d4df0", "c6454c00", "c7451001000000"),
                (STS_OFFSET, "488d4d10", "c6456c00", "488d442430"),
                (NEWS_OFFSET, "488d4df0", "c6454c00", "488d55f0"),
                (PING_OFFSET, "488d4c2430", "8bc53886e8010000", "0f95c0"),
            ] {
                let lead = hx(lead);
                let call = offset + lead.len();
                let mut bytes = lead.clone();
                bytes.push(CALL_OPCODE);
                bytes.extend_from_slice(&rel32(text_va(call), CALL_LEN, text_va(CTOR_OFFSET)));
                bytes.push(NOP);
                bytes.extend_from_slice(&hx(replayed));
                bytes.extend_from_slice(&hx(trail));
                put(&mut image, offset, &bytes);
            }
            put(&mut image, S3_VERIFY_OFFSET, &hx(S3_VERIFY_SSL_WRITE));
        }

        put(&mut image, HANDLER_OFFSET, &handler_bytes());
        put(&mut image, GET_TICKET_OFFSET, &get_ticket_bytes());
        image
    }

    fn ctor_bytes() -> Vec<u8> {
        let mut bytes = hx(CONFIG_CONSTRUCTOR_HEAD);
        bytes.push(CALL_OPCODE);
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx(CONFIG_CONSTRUCTOR_TAIL));
        bytes
    }

    fn handler_bytes() -> Vec<u8> {
        let mut bytes = hx(concat!(
            "48895c2410",
            "4889742418",
            "48897c2420",
            "55",
            "4154",
            "4155",
            "4156",
            "4157",
            "488dac2450faffff",
            "4881ecb0060000",
            "488bf2",
            "488bd9",
            "4533ff",
            "4489bde0050000",
            "448b32",
            "8b7a04",
            "4488bde0050000",
            "488d05",
        ));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("488944244044897c24480f28442440660f7f4424504c8d05"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("488d542450488d8de0050000e8"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("b8020000004438bde00500000f45f8488d0d"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("443bb3"));
        bytes.extend_from_slice(&TICKET_HANDLE_FIELD.to_le_bytes());
        bytes.extend_from_slice(&hx("7411"));
        bytes
    }

    fn get_ticket_bytes() -> Vec<u8> {
        let handle = TICKET_HANDLE_FIELD.to_le_bytes();
        let mut bytes = hx("40534883ec20488bd9c681e802000001488d0d");
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("488d15"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.push(CALL_OPCODE);
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("83bb"));
        bytes.extend_from_slice(&handle);
        bytes.extend_from_slice(&hx("00743d488d0d"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("ff15"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("8b93"));
        bytes.extend_from_slice(&handle);
        bytes.extend_from_slice(&hx(
            "488b08488b01ff9088000000488d8b8c03000033d241b8000a0000e8",
        ));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("c783"));
        bytes.extend_from_slice(&TICKET_LENGTH_FIELD.to_le_bytes());
        bytes.extend_from_slice(&EMPTY_TICKET_LENGTH.to_le_bytes());
        bytes.extend_from_slice(&hx("488d0d"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("ff15"));
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        bytes.extend_from_slice(&hx("33d2488b08488b01ff50708983"));
        bytes.extend_from_slice(&handle);
        bytes.extend_from_slice(&hx(GET_TICKET_EPILOGUE));
        bytes
    }

    #[test]
    fn plans_the_six_base_patches() {
        let image = fixture(false);
        let edits = plan_patches(&image, false).expect("plan");
        let patched = apply_edits(&image, &edits);

        assert_eq!(&patched[SIG_OFFSET..SIG_OFFSET + 6], &[NOP; 6]);
        assert_eq!(
            &patched[SLOT_OFFSET..SLOT_OFFSET + 8],
            &text_va(SONIC_OFFSET).to_le_bytes()
        );
        // The shadow yes-byte: MOV AL,1 -> MOV AL,0.
        let shadow_yes = SHADOW_OFFSET
            + hx(SHADOW_HEAD).len()
            + 4
            + hx(SHADOW_MID_A).len()
            + 4
            + hx(SHADOW_MID_B).len();
        assert_eq!(patched[shadow_yes], SHADOW_NO);
        // The chat and AGID-enable bool defaults: on -> off.
        let chat_default = CHAT_SITE_OFFSET + 7 + 7 + CALL_LEN + hx(MOV_R8B).len();
        assert_eq!(patched[chat_default], DEFAULT_OFF);
        let enable_default = AGID_ENABLE_SITE + 7 + 7 + CALL_LEN + hx(MOV_R8B).len();
        assert_eq!(patched[enable_default], DEFAULT_OFF);
        // The two cooldown int32 defaults: forever.
        let secs_default = AGID_SECS_SITE + 7 + 7 + CALL_LEN + hx(MOV_R8D).len();
        assert_eq!(
            &patched[secs_default..secs_default + 4],
            &COOLDOWN_FOREVER.to_le_bytes()
        );
        let button_default = AGID_BUTTON_SITE + 7 + 7 + CALL_LEN + hx(MOV_R8D).len();
        assert_eq!(
            &patched[button_default..button_default + 4],
            &COOLDOWN_FOREVER.to_le_bytes()
        );
        // The offline ticket code: it starts at the request and ends with a
        // call plus epilogue, and the request bytes are gone.
        let request = find_unique(&image, &get_ticket_pattern(), "req").expect("ticket");
        let site = request.marks["request_start"];
        assert_eq!(patched[site], 0xC7); // MOV_DWORD_RBX opcode
        assert_ne!(&patched[site..site + 2], &image[site..site + 2]);
    }

    #[test]
    fn base_patch_keeps_the_aws_sites_untouched() {
        let image = fixture(true);
        let edits = plan_patches(&image, false).expect("plan");
        let patched = apply_edits(&image, &edits);
        assert_eq!(&patched[CAVE_OFFSET..CAVE_OFFSET + 4], &[INT3; 4]);
        assert_eq!(
            &patched[S3_OFFSET..S3_OFFSET + 16],
            &image[S3_OFFSET..S3_OFFSET + 16]
        );
    }

    #[test]
    fn plans_the_aws_proxy_patch() {
        let image = fixture(true);
        let edits = plan_patches(&image, true).expect("plan");
        let patched = apply_edits(&image, &edits);
        // The S3 call now returns into a jump to a cave.
        let s3_site = S3_OFFSET + hx("488d4c2450").len() + CALL_LEN;
        assert_eq!(patched[s3_site], JUMP_OPCODE);
        // The first cave opens by writing the proxy host's first dword into the
        // config (MOV dword ptr [RAX+0xA0], "127.").
        let mut host_write = hx(MOV_DWORD_RAX);
        host_write.extend_from_slice(&CONFIG_PROXY_HOST.to_le_bytes());
        host_write.extend_from_slice(&AWS_PROXY_HOST[..4]);
        assert_eq!(
            &patched[CAVE_OFFSET..CAVE_OFFSET + host_write.len()],
            host_write.as_slice()
        );
        // The S3 verifySSL immediate is cleared.
        assert_eq!(
            patched[S3_VERIFY_OFFSET + S3_VERIFY_SSL_IMMEDIATE],
            DEFAULT_OFF
        );
        assert!(is_patched(&image, &patched, true).expect("verify"));
    }

    #[test]
    fn verify_build_rejects_a_wrong_byte() {
        let mut data = fixture(false);
        let mut hasher = Sha256::new();
        hasher.update(&data);
        let expected = hex::encode(hasher.finalize());
        verify_build(&data, &expected).expect("the exact build passes");
        // Flip one byte: the build no longer matches.
        data[0x50] ^= 0xFF;
        assert!(matches!(
            verify_build(&data, &expected),
            Err(PatchError::WrongBuild { .. })
        ));
    }

    #[test]
    fn expected_sha256_is_a_full_digest() {
        assert_eq!(EXPECTED_SHA256.len(), 64);
        assert!(EXPECTED_SHA256.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn build_patched_refuses_a_foreign_build() {
        let dir = tempfile::tempdir().expect("tempdir");
        let official = dir.path().join(OFFICIAL_EXE_NAME);
        let patched = dir.path().join(PATCHED_EXE_NAME);
        fs::write(&official, fixture(false)).expect("official");
        // The fixture is not build 25810808, so the build check refuses it and
        // writes no copy.
        assert!(matches!(
            build_patched(&official, &patched, false),
            Err(PatchError::WrongBuild { .. })
        ));
        assert!(!patched.exists());
    }

    #[test]
    fn ensure_patched_reports_a_missing_official() {
        let dir = tempfile::tempdir().expect("tempdir");
        let patched = dir.path().join(PATCHED_EXE_NAME);
        assert!(matches!(
            ensure_patched(&patched),
            Err(PatchError::MissingOfficial(_))
        ));
    }

    #[test]
    fn missing_signature_is_an_error() {
        let image = vec![0u8; IMAGE_LEN];
        assert!(matches!(
            plan_certificate(&image),
            Err(PatchError::SignatureMissing(_))
        ));
    }

    /// The real-client check, run by hand: `NW_CLIENT_BIN64=<Bin64> cargo test -p launcher
    /// -- --ignored real_client`. It needs the official build-25810808 `NewWorld.exe` and a
    /// `BlightedNewWorld.exe` made by `scripts/patch-client.py` without `--aws-proxy` in that
    /// folder, and checks that this port makes the same bytes.
    #[test]
    #[ignore = "needs the installed client; set NW_CLIENT_BIN64"]
    fn real_client_copy_matches_the_python_copy() {
        let bin64 = PathBuf::from(std::env::var("NW_CLIENT_BIN64").expect("NW_CLIENT_BIN64"));
        let original = read_all(&bin64.join(OFFICIAL_EXE_NAME)).expect("official");
        verify_build(&original, EXPECTED_SHA256).expect("build 25810808");
        let edits = plan_patches(&original, false).expect("base plan");
        plan_patches(&original, true).expect("the AWS proxy sites are found too");
        let reference = read_all(&bin64.join(PATCHED_EXE_NAME)).expect("reference copy");
        assert!(
            apply_edits(&original, &edits) == reference,
            "the port differs from the Python copy"
        );
    }

    #[test]
    fn ticket_field_constants_match_the_signatures() {
        // The handle and length field immediates appear inside the signatures.
        assert_eq!(TICKET_HANDLE_FIELD.to_le_bytes(), [0xF0, 0x02, 0x00, 0x00]);
        assert_eq!(TICKET_LENGTH_FIELD.to_le_bytes(), [0x88, 0x03, 0x00, 0x00]);
    }
}
