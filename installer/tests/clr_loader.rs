// SPDX-License-Identifier: MIT
#![allow(clippy::unwrap_used)]
use fenix_patch::{clr_loader, core::RealWine, fsx, json::Value, system::Host};
use std::{fs, os::unix::fs::PermissionsExt};

#[test]
fn native_only_loader_settings_are_backed_up_and_repaired_once() {
    for value in ["native", "n", "builtin", "", "native,builtin"] {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("prefix");
        let runner = temp.path().join("runner");
        fs::create_dir_all(&prefix).unwrap();
        fs::create_dir_all(runner.join("files/bin")).unwrap();
        fs::write(prefix.join("override"), value).unwrap();
        let executable = runner.join("files/bin/wine");
        fs::write(&executable, b"#!/bin/sh\nif [ \"$2\" = query ]; then\n read -r value < \"$WINEPREFIX/override\" || true\n printf '    mscoree    REG_SZ    %s\\n' \"$value\"\nelif [ \"$2\" = add ]; then\n printf '%s' \"$9\" > \"$WINEPREFIX/override\"\nfi\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let host = Host::new(temp.path().into());
        let log = fs::File::create(temp.path().join("wine.log")).unwrap();
        let wine = RealWine::new(&host, &prefix, &runner, &log);
        let migrated = clr_loader::prepare(&host, &wine).unwrap();
        assert_eq!(migrated, ["native", "n"].contains(&value));
        assert!(!clr_loader::prepare(&host, &wine).unwrap());
        let backup = prefix.join(".fenix-clr-loader.json");
        if migrated {
            let state: Value = fsx::read_json(&backup).unwrap();
            assert_eq!(state["changes"].as_array().unwrap().len(), 1);
            assert_eq!(state["changes"][0]["before"], value);
            assert_eq!(
                fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::read_to_string(prefix.join("override")).unwrap(),
                "native,builtin"
            );
            fs::write(prefix.join("override"), "native").unwrap();
            fs::write(&backup, "invalid backup").unwrap();
            assert!(clr_loader::prepare(&host, &wine).is_err());
            assert_eq!(
                fs::read_to_string(prefix.join("override")).unwrap(),
                "native"
            );
        } else {
            assert!(!backup.exists());
        }
    }
}

#[test]
fn unknown_types_duplicate_values_and_explicit_policies_survive() {
    for value in ["native", "NATIVE", "n"] {
        assert_eq!(
            clr_loader::native_only(&format!("mscoree REG_SZ {value}\n")),
            Some(value)
        );
    }
    for output in [
        "other REG_SZ native\n",
        "mscoree REG_EXPAND_SZ native\n",
        "mscoree REG_SZ native\nmscoree REG_SZ native\n",
        "mscoree REG_SZ builtin\n",
        "mscoree REG_SZ native,builtin\n",
        "mscoree REG_SZ \n",
    ] {
        assert!(clr_loader::native_only(output).is_none());
    }
}

fn pe_fixture(machine: u16, marker: Option<&[u8]>) -> Vec<u8> {
    let mut bytes = vec![0u8; 256];
    bytes[0..2].copy_from_slice(b"MZ");
    let lfanew = 128u32;
    bytes[0x3c..0x40].copy_from_slice(&lfanew.to_le_bytes());
    if let Some(marker) = marker {
        bytes[64..64 + marker.len()].copy_from_slice(marker);
    }
    bytes[128..132].copy_from_slice(b"PE\0\0");
    bytes[132..134].copy_from_slice(&machine.to_le_bytes());
    bytes
}

#[test]
fn native_loader_rejects_wine_builtins_placeholders_wrong_arch_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let sys32 = dir.path().join("drive_c/Windows/System32");
    let wow64 = dir.path().join("drive_c/Windows/SysWOW64");
    fs::create_dir_all(&sys32).unwrap();
    fs::create_dir_all(&wow64).unwrap();

    assert!(!clr_loader::native_loader_ready(dir.path()));

    fs::write(
        sys32.join("MSCOREE.DLL"),
        pe_fixture(clr_loader::PE_MACHINE_AMD64, None),
    )
    .unwrap();
    fs::write(
        wow64.join("mscoree.dll"),
        pe_fixture(clr_loader::PE_MACHINE_I386, None),
    )
    .unwrap();
    assert!(clr_loader::native_loader_ready(dir.path()));

    fs::write(
        sys32.join("MSCOREE.DLL"),
        pe_fixture(clr_loader::PE_MACHINE_AMD64, Some(b"Wine builtin DLL")),
    )
    .unwrap();
    assert_eq!(clr_loader::loader_status(dir.path()), (false, true));
    assert!(!clr_loader::native_loader_ready(dir.path()));

    fs::write(
        sys32.join("MSCOREE.DLL"),
        pe_fixture(clr_loader::PE_MACHINE_AMD64, None),
    )
    .unwrap();
    fs::write(
        wow64.join("mscoree.dll"),
        pe_fixture(clr_loader::PE_MACHINE_I386, Some(b"Wine placeholder DLL")),
    )
    .unwrap();
    assert_eq!(clr_loader::loader_status(dir.path()), (true, false));

    fs::write(
        wow64.join("mscoree.dll"),
        pe_fixture(clr_loader::PE_MACHINE_AMD64, None),
    )
    .unwrap();
    assert_eq!(clr_loader::loader_status(dir.path()), (true, false));

    let external = dir.path().join("external.dll");
    fs::write(&external, pe_fixture(clr_loader::PE_MACHINE_I386, None)).unwrap();
    fs::remove_file(wow64.join("mscoree.dll")).unwrap();
    std::os::unix::fs::symlink(&external, wow64.join("mscoree.dll")).unwrap();
    assert_eq!(clr_loader::loader_status(dir.path()), (true, false));
}

fn synthetic_uncompressed_cab(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut entries = Vec::new();
    for &(name, data) in files {
        entries.push((name, payload.len() as u32, data.len() as u32));
        payload.extend_from_slice(data);
    }
    let mut cfdata = Vec::new();
    let mut block_count = 0u16;
    for chunk in payload.chunks(64) {
        cfdata.extend_from_slice(&0u32.to_le_bytes());
        cfdata.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        cfdata.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        cfdata.extend_from_slice(chunk);
        block_count += 1;
    }
    let mut cffiles = Vec::new();
    for (name, offset, size) in entries {
        cffiles.extend_from_slice(&size.to_le_bytes());
        cffiles.extend_from_slice(&offset.to_le_bytes());
        cffiles.extend_from_slice(&0u16.to_le_bytes());
        cffiles.extend_from_slice(&0u16.to_le_bytes());
        cffiles.extend_from_slice(&0u16.to_le_bytes());
        cffiles.extend_from_slice(&0u16.to_le_bytes());
        cffiles.extend_from_slice(name.as_bytes());
        cffiles.push(0);
    }
    let reserve_header = [0u8; 20];
    let coff_files = (36 + 4 + reserve_header.len() + 8) as u32;
    let coff_cab_start = coff_files + cffiles.len() as u32;
    let cb_cabinet = coff_cab_start + cfdata.len() as u32;
    let mut cab = Vec::new();
    cab.extend_from_slice(b"MSCF");
    cab.extend_from_slice(&0u32.to_le_bytes());
    cab.extend_from_slice(&cb_cabinet.to_le_bytes());
    cab.extend_from_slice(&0u32.to_le_bytes());
    cab.extend_from_slice(&coff_files.to_le_bytes());
    cab.extend_from_slice(&0u32.to_le_bytes());
    cab.extend_from_slice(&[3, 1]);
    cab.extend_from_slice(&1u16.to_le_bytes());
    cab.extend_from_slice(&(files.len() as u16).to_le_bytes());
    cab.extend_from_slice(&0x0004u16.to_le_bytes());
    cab.extend_from_slice(&0u16.to_le_bytes());
    cab.extend_from_slice(&0u16.to_le_bytes());
    cab.extend_from_slice(&(reserve_header.len() as u16).to_le_bytes());
    cab.extend_from_slice(&[0u8, 0u8]);
    cab.extend_from_slice(&reserve_header);
    cab.extend_from_slice(&coff_cab_start.to_le_bytes());
    cab.extend_from_slice(&block_count.to_le_bytes());
    cab.extend_from_slice(&0u16.to_le_bytes());
    cab.extend_from_slice(&cffiles);
    cab.extend_from_slice(&cfdata);
    cab
}

#[test]
fn cab_extractor_reads_both_mscoree_members_and_rejects_compressed_cabs() {
    let prefix_blob = vec![0xAAu8; 100];
    let x64_blob: Vec<u8> = (0..180u8).collect();
    let x86_blob: Vec<u8> = (0..140u8).rev().collect();
    let suffix_blob = vec![0x55u8; 200];
    let cab = synthetic_uncompressed_cab(&[
        ("_001_other", &prefix_blob),
        ("_003_mscoree_dll_amd64", &x64_blob),
        ("_003_mscoree_dll_x86", &x86_blob),
        ("_004_after", &suffix_blob),
    ]);
    let mut cursor = std::io::Cursor::new(cab);
    let (x64, x86) = clr_loader::extract_mscoree_from_cab(&mut cursor).unwrap();
    assert_eq!(x64, x64_blob);
    assert_eq!(x86, x86_blob);

    let mut compressed = synthetic_uncompressed_cab(&[
        ("_003_mscoree_dll_amd64", b"x64"),
        ("_003_mscoree_dll_x86", b"x86"),
    ]);
    compressed[66] = 1;
    let mut cursor = std::io::Cursor::new(compressed);
    assert!(clr_loader::extract_mscoree_from_cab(&mut cursor).is_err());
}

#[test]
#[ignore = "requires local Microsoft dotNetFx40_Full_x86_x64.exe download"]
fn extracts_and_installs_real_native_mscoree_from_dotnet40_installer() {
    let package = std::path::PathBuf::from(
        std::env::var("DOTNET40_PACKAGE").expect("DOTNET40_PACKAGE env var"),
    );
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("drive_c/windows/system32")).unwrap();
    fs::create_dir_all(dir.path().join("drive_c/windows/syswow64")).unwrap();
    clr_loader::install_native_mscoree(dir.path(), &package).unwrap();
    assert!(clr_loader::native_loader_ready(dir.path()));
}
