// SPDX-License-Identifier: MIT
//! Preserve native CLR priority without disabling Wine's IL-only assembly loader.
use crate::{
    Error, Result, argv,
    core::{DOWNLOADS, Wine, wine_binary},
    fsx::{self, read_json, regular, write_json},
    json::{Value, json},
    process::{self, Cmd, Input, Output},
    py,
    system::System,
};
use sevenz_rust2::{ArchiveReader, Password};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub const MSCOREE_OVERRIDE: &str = "native,builtin";
pub const PE_MACHINE_I386: u16 = 0x014c;
pub const PE_MACHINE_AMD64: u16 = 0x8664;
pub const MSCOREE_X64_SHA256: &str =
    "93077039e6606decda91ea85e785227e0aeecf01356f257c35fce1446b0a0c91";
pub const MSCOREE_X86_SHA256: &str =
    "24d1919b63ed444f5c6629626c239ec78a5bb7a3f29b154feea03a6fb8f26148";
const KEY: &str = r"HKCU\Software\Wine\DllOverrides";
const WINE_BUILTIN_MARKER: &[u8] = b"Wine builtin DLL";
const WINE_PLACEHOLDER_MARKER: &[u8] = b"Wine placeholder DLL";
const MSCOREE_X64_MEMBER: &str = "_003_mscoree_dll_amd64";
const MSCOREE_X86_MEMBER: &str = "_003_mscoree_dll_x86";
const SEVEN_Z_SIGNATURE: &[u8; 6] = b"7z\xbc\xaf\x27\x1c";
const MAX_DOTNET40_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SFX_STUB_BYTES: usize = 1024 * 1024;
const MAX_MSCOREE_BYTES: u32 = 4 * 1024 * 1024;
const INVALID_DOTNET40: &str = "The Microsoft .NET Framework 4.0 package is invalid; native mscoree.dll could not be extracted.";

/// Only an unambiguous native-only value is eligible for migration.
pub fn native_only(output: &str) -> Option<&str> {
    let values: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.trim_start().split_once(char::is_whitespace)?;
            if !name.eq_ignore_ascii_case("mscoree") {
                return None;
            }
            let (kind, value) = rest.trim_start().split_once(char::is_whitespace)?;
            Some((kind, value.trim()))
        })
        .collect();
    match values.as_slice() {
        [("REG_SZ", value)]
            if value.eq_ignore_ascii_case("native") || value.eq_ignore_ascii_case("n") =>
        {
            Some(*value)
        }
        _ => None,
    }
}

/// Caller owns the profile lock. Use Wine's registry service, retaining a backup
/// before changing a value; never replace a DLL or touch per-application choices.
pub fn prepare(system: &dyn System, wine: &dyn Wine) -> Result<bool> {
    let mut cmd = Cmd::new(argv![
        wine_binary(wine.runner()),
        "reg",
        "query",
        KEY,
        "/v",
        "mscoree"
    ]);
    cmd.env = Some(wine.env());
    cmd.cwd = Some(wine.prefix());
    cmd.stdin = Input::Null;
    cmd.output = Output::Capture;
    cmd.timeout = Some(30);
    let result = process::run(&cmd, &|| system.interrupted())?;
    if result.code != 0 {
        return Ok(false);
    }
    if result.stdout.len() > 16384 {
        return Err(Error::patch("CLR registry response is too large."));
    }
    let output = String::from_utf8_lossy(&result.stdout);
    let Some(before) = native_only(&output) else {
        return Ok(false);
    };
    let path = wine.prefix().join(".fenix-clr-loader.json");
    let mut backup: Value = if path.symlink_metadata().is_ok() {
        read_json(regular(&path, Some(65536))?)?
    } else {
        json!({"schema":1,"changes":[]})
    };
    if backup["schema"] != 1 || !backup["changes"].as_array().is_some_and(|v| v.len() < 32) {
        return Err(Error::patch(
            "The saved CLR loader settings could not be verified.",
        ));
    }
    backup["changes"].as_array_mut().ok_or_else(|| Error::patch("Invalid CLR loader backup."))?
        .push(json!({"key":KEY,"name":"mscoree","kind":"REG_SZ","before":before,"after":MSCOREE_OVERRIDE}));
    write_json(&path, &backup)?;
    wine.reg(KEY, "mscoree", MSCOREE_OVERRIDE, "REG_SZ")?;
    Ok(true)
}

fn open_nofollow(path: &Path) -> Result<fs::File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|error| Error::io_path(&error, path))?;
    if !file
        .metadata()
        .map_err(|error| Error::io_path(&error, path))?
        .is_file()
    {
        return Err(Error::patch("Expected a regular file."));
    }
    Ok(file)
}

fn windows_file_path(prefix: &Path, parts: &[&str]) -> Result<PathBuf> {
    let mut path = fsx::resolve_strict(prefix)?;
    for part in parts {
        let mut matches = Vec::new();
        for (count, entry) in fs::read_dir(&path)
            .map_err(|error| Error::io_path(&error, &path))?
            .enumerate()
        {
            if count >= 4096 {
                return Err(Error::patch(".NET directory contains too many entries."));
            }
            let entry = entry.map_err(|error| Error::io_path(&error, &path))?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(part))
            {
                matches.push(entry.path());
            }
        }
        if matches.len() != 1 {
            return Err(Error::patch(".NET file is missing or ambiguous."));
        }
        path = matches
            .pop()
            .ok_or_else(|| Error::patch(".NET file is missing."))?;
        if fs::symlink_metadata(&path)
            .map_err(|error| Error::io_path(&error, &path))?
            .file_type()
            .is_symlink()
        {
            return Err(Error::patch(".NET file path contains a symbolic link."));
        }
    }
    Ok(path)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Verify that `header` begins a native Windows PE image for `expected_machine`
/// and does not carry Wine's builtin or placeholder DLL markers.
pub fn is_native_pe_header(header: &[u8], expected_machine: u16) -> bool {
    if header.len() < 64 || &header[0..2] != b"MZ" {
        return false;
    }
    let e_lfanew =
        u32::from_le_bytes([header[0x3c], header[0x3d], header[0x3e], header[0x3f]]) as usize;
    if !(64..=4096).contains(&e_lfanew) || e_lfanew + 6 > header.len() {
        return false;
    }
    if &header[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return false;
    }
    let machine = u16::from_le_bytes([header[e_lfanew + 4], header[e_lfanew + 5]]);
    if machine != expected_machine {
        return false;
    }
    let stub = &header[64..e_lfanew];
    !contains_bytes(stub, WINE_BUILTIN_MARKER) && !contains_bytes(stub, WINE_PLACEHOLDER_MARKER)
}

pub fn is_native_pe_dll(path: &Path, expected_machine: u16) -> Result<bool> {
    let mut file = open_nofollow(path)?;
    let len = file
        .metadata()
        .map_err(|error| Error::io_path(&error, path))?
        .len();
    if !(128..=16 * 1024 * 1024).contains(&len) {
        return Ok(false);
    }
    let mut header = vec![0u8; (len as usize).min(4096)];
    file.read_exact(&mut header)
        .map_err(|error| Error::io_path(&error, path))?;
    Ok(is_native_pe_header(&header, expected_machine))
}

/// Check whether `system32/mscoree.dll` (x64) and `syswow64/mscoree.dll` (x86)
/// are native Windows PE DLLs rather than Wine builtin/placeholder stubs.
pub fn loader_status(prefix: &Path) -> (bool, bool) {
    let check = |folder, machine| -> bool {
        windows_file_path(prefix, &["drive_c", "windows", folder, "mscoree.dll"])
            .and_then(|path| is_native_pe_dll(&path, machine))
            .unwrap_or(false)
    };
    (
        check("system32", PE_MACHINE_AMD64),
        check("syswow64", PE_MACHINE_I386),
    )
}

pub fn native_loader_ready(prefix: &Path) -> bool {
    let (x64, x86) = loader_status(prefix);
    x64 && x86
}

struct OffsetReader {
    file: fs::File,
    base: u64,
    len: u64,
    pos: u64,
}

impl OffsetReader {
    fn new(mut file: fs::File, base: u64, len: u64) -> io::Result<Self> {
        file.seek(SeekFrom::Start(base))?;
        Ok(Self {
            file,
            base,
            len,
            pos: 0,
        })
    }
}

impl Read for OffsetReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.len.saturating_sub(self.pos);
        if remaining == 0 {
            return Ok(0);
        }
        let max = buf
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let count = self.file.read(&mut buf[..max])?;
        self.pos = self.pos.saturating_add(count as u64);
        Ok(count)
    }
}

impl Seek for OffsetReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next = match style {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.len) + i128::from(delta),
        };
        if next < 0 || next > i128::from(self.len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek out of archive bounds",
            ));
        }
        let next = next as u64;
        self.file.seek(SeekFrom::Start(self.base + next))?;
        self.pos = next;
        Ok(next)
    }
}

struct CountingReader<'a, R: Read + ?Sized> {
    inner: &'a mut R,
    pos: u64,
}

impl<'a, R: Read + ?Sized> CountingReader<'a, R> {
    fn new(inner: &'a mut R) -> Self {
        Self { inner, pos: 0 }
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<()> {
        self.inner
            .read_exact(buf)
            .map_err(|_| Error::patch(INVALID_DOTNET40))?;
        self.pos = self
            .pos
            .checked_add(buf.len() as u64)
            .ok_or_else(|| Error::patch(INVALID_DOTNET40))?;
        Ok(())
    }

    fn skip(&mut self, mut count: u64) -> Result<()> {
        let mut scratch = [0u8; 8192];
        while count > 0 {
            let chunk = (count as usize).min(scratch.len());
            self.read_exact_bytes(&mut scratch[..chunk])?;
            count -= chunk as u64;
        }
        Ok(())
    }

    fn read_cstr(&mut self, max_len: usize) -> Result<String> {
        let mut bytes = Vec::with_capacity(64);
        let mut one = [0u8; 1];
        loop {
            self.read_exact_bytes(&mut one)?;
            if one[0] == 0 {
                break;
            }
            if bytes.len() >= max_len {
                return Err(Error::patch(INVALID_DOTNET40));
            }
            bytes.push(one[0]);
        }
        String::from_utf8(bytes).map_err(|_| Error::patch(INVALID_DOTNET40))
    }
}

fn le_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Stream-extract `_003_mscoree_dll_amd64` and `_003_mscoree_dll_x86` from an
/// uncompressed (`typeCompress == 0`) Microsoft Cabinet (`netfx_Core.mzz`).
pub fn extract_mscoree_from_cab(reader: &mut dyn Read) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut input = CountingReader::new(reader);
    let mut header = [0u8; 36];
    input.read_exact_bytes(&mut header)?;
    if &header[0..4] != b"MSCF" {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    let coff_files = u64::from(le_u32(&header, 16));
    let folder_count = usize::from(le_u16(&header, 26));
    let file_count = usize::from(le_u16(&header, 28));
    let flags = le_u16(&header, 30);
    if folder_count == 0
        || folder_count > 4096
        || file_count == 0
        || file_count > 16384
        || flags & 0x0003 != 0
    {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    let (cb_cf_folder, cb_cf_data) = if flags & 0x0004 != 0 {
        let mut reserve = [0u8; 4];
        input.read_exact_bytes(&mut reserve)?;
        let cb_cf_header = u64::from(le_u16(&reserve, 0));
        input.skip(cb_cf_header)?;
        (u64::from(reserve[2]), u64::from(reserve[3]))
    } else {
        (0, 0)
    };
    let mut folders = Vec::with_capacity(folder_count);
    for _ in 0..folder_count {
        let mut entry = [0u8; 8];
        input.read_exact_bytes(&mut entry)?;
        if cb_cf_folder > 0 {
            input.skip(cb_cf_folder)?;
        }
        folders.push((
            u64::from(le_u32(&entry, 0)),
            le_u16(&entry, 4),
            le_u16(&entry, 6),
        ));
    }
    if input.pos > coff_files {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    input.skip(coff_files - input.pos)?;

    struct Target {
        folder: usize,
        start: u64,
        size: usize,
        out: Vec<u8>,
    }
    let mut x64: Option<Target> = None;
    let mut x86: Option<Target> = None;
    for _ in 0..file_count {
        let mut entry = [0u8; 16];
        input.read_exact_bytes(&mut entry)?;
        let size = le_u32(&entry, 0);
        let folder_offset = u64::from(le_u32(&entry, 4));
        let folder_index = usize::from(le_u16(&entry, 8));
        let name = input.read_cstr(256)?;
        if name == MSCOREE_X64_MEMBER || name == MSCOREE_X86_MEMBER {
            if size == 0 || size > MAX_MSCOREE_BYTES || folder_index >= folders.len() {
                return Err(Error::patch(INVALID_DOTNET40));
            }
            let target = Target {
                folder: folder_index,
                start: folder_offset,
                size: size as usize,
                out: Vec::with_capacity(size as usize),
            };
            if name == MSCOREE_X64_MEMBER {
                if x64.is_some() {
                    return Err(Error::patch(INVALID_DOTNET40));
                }
                x64 = Some(target);
            } else {
                if x86.is_some() {
                    return Err(Error::patch(INVALID_DOTNET40));
                }
                x86 = Some(target);
            }
        }
    }
    let (mut x64, mut x86) = match (x64, x86) {
        (Some(x64), Some(x86)) => (x64, x86),
        _ => return Err(Error::patch(INVALID_DOTNET40)),
    };
    if x64.folder != x86.folder {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    let (folder_start, block_count, compress) = folders[x64.folder];
    if compress != 0 || input.pos > folder_start {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    input.skip(folder_start - input.pos)?;

    let mut uoffset = 0u64;
    let mut block_buf = Vec::new();
    for _ in 0..block_count {
        let mut hdr = [0u8; 8];
        input.read_exact_bytes(&mut hdr)?;
        let cb_data = usize::from(le_u16(&hdr, 4));
        let cb_uncomp = usize::from(le_u16(&hdr, 6));
        if cb_data != cb_uncomp {
            return Err(Error::patch(INVALID_DOTNET40));
        }
        if cb_cf_data > 0 {
            input.skip(cb_cf_data)?;
        }
        block_buf.resize(cb_data, 0);
        input.read_exact_bytes(&mut block_buf)?;
        let block_end = uoffset
            .checked_add(cb_uncomp as u64)
            .ok_or_else(|| Error::patch(INVALID_DOTNET40))?;
        for target in [&mut x64, &mut x86] {
            let target_end = target.start + target.size as u64;
            let copy_start = target.start.max(uoffset);
            let copy_end = target_end.min(block_end);
            if copy_start < copy_end {
                let lo = (copy_start - uoffset) as usize;
                let hi = (copy_end - uoffset) as usize;
                target.out.extend_from_slice(&block_buf[lo..hi]);
            }
        }
        uoffset = block_end;
        if x64.out.len() == x64.size && x86.out.len() == x86.size {
            break;
        }
    }
    if x64.out.len() != x64.size || x86.out.len() != x86.size {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    Ok((x64.out, x86.out))
}

/// Extract Microsoft's verified x64 and x86 `mscoree.dll` binaries from the
/// pinned `dotNetFx40_Full_x86_x64.exe` package without invoking external tools.
pub fn extract_mscoree_from_dotnet40(package: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut file = open_nofollow(package)?;
    let total_len = file
        .metadata()
        .map_err(|error| Error::io_path(&error, package))?
        .len();
    if total_len <= SEVEN_Z_SIGNATURE.len() as u64 || total_len > MAX_DOTNET40_BYTES {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    let mut hasher = Sha256::new();
    let mut stub = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buf)
            .map_err(|error| Error::io_path(&error, package))?;
        if count == 0 {
            break;
        }
        hasher.update(&buf[..count]);
        if stub.len() < MAX_SFX_STUB_BYTES {
            let take = (MAX_SFX_STUB_BYTES - stub.len()).min(count);
            stub.extend_from_slice(&buf[..take]);
        }
    }
    if py::hex(&hasher.finalize()) != DOWNLOADS[0].2 {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    let offset = stub
        .windows(SEVEN_Z_SIGNATURE.len())
        .position(|window| window == SEVEN_Z_SIGNATURE)
        .ok_or_else(|| Error::patch(INVALID_DOTNET40))? as u64;
    let source = OffsetReader::new(file, offset, total_len - offset)
        .map_err(|error| Error::io_path(&error, package))?;
    let mut reader = ArchiveReader::new(source, Password::empty())
        .map_err(|_| Error::patch(INVALID_DOTNET40))?;
    reader.set_thread_count(2);
    let mut extracted: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut extraction_error: Option<Error> = None;
    let _ = reader.for_each_entries(|entry, input| {
        if extracted.is_some() {
            return Ok(false);
        }
        if entry.name.eq_ignore_ascii_case("netfx_Core.mzz") {
            match extract_mscoree_from_cab(input) {
                Ok(pair) => {
                    extracted = Some(pair);
                    return Ok(false);
                }
                Err(error) => {
                    extraction_error = Some(error);
                    return Ok(false);
                }
            }
        }
        if entry.has_stream && entry.size > 0 && io::copy(input, &mut io::sink()).is_err() {
            extraction_error = Some(Error::patch(INVALID_DOTNET40));
            return Ok(false);
        }
        Ok(true)
    });
    if let Some(error) = extraction_error {
        return Err(error);
    }
    let (x64, x86) = extracted.ok_or_else(|| Error::patch(INVALID_DOTNET40))?;
    if fsx::digest_bytes(&x64) != MSCOREE_X64_SHA256
        || fsx::digest_bytes(&x86) != MSCOREE_X86_SHA256
        || !is_native_pe_header(&x64, PE_MACHINE_AMD64)
        || !is_native_pe_header(&x86, PE_MACHINE_I386)
    {
        return Err(Error::patch(INVALID_DOTNET40));
    }
    Ok((x64, x86))
}

fn write_loader_dll(prefix: &Path, folder: &str, bytes: &[u8]) -> Result<()> {
    let dir = windows_file_path(prefix, &["drive_c", "windows", folder])?;
    let mut matches = Vec::new();
    for (count, entry) in fs::read_dir(&dir)
        .map_err(|error| Error::io_path(&error, &dir))?
        .enumerate()
    {
        if count >= 4096 {
            return Err(Error::patch(".NET directory contains too many entries."));
        }
        let entry = entry.map_err(|error| Error::io_path(&error, &dir))?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("mscoree.dll"))
        {
            matches.push(entry.path());
        }
    }
    if matches.len() > 1 {
        return Err(Error::patch(".NET file is ambiguous."));
    }
    let target = matches.pop().unwrap_or_else(|| dir.join("mscoree.dll"));
    fsx::atomic(&target, bytes, 0o644)
}

/// Install verified native Microsoft `mscoree.dll` binaries into `system32`
/// (x64) and `syswow64` (x86) so `mscoree=native,builtin` loads Microsoft's
/// .NET Framework CLR instead of falling back to Wine Mono.
pub fn install_native_mscoree(prefix: &Path, package: &Path) -> Result<()> {
    let (x64, x86) = extract_mscoree_from_dotnet40(package)?;
    write_loader_dll(prefix, "system32", &x64)?;
    write_loader_dll(prefix, "syswow64", &x86)?;
    Ok(())
}
