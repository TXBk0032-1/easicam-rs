use std::path::{Path, PathBuf};

/// Icon sizes drawn by assets/icon/make-icon.ps1.
const ICON_SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];

fn main() {
    println!("cargo:rerun-if-changed=assets/easicam.manifest");
    for size in ICON_SIZES {
        println!("cargo:rerun-if-changed=assets/icon/icon-{size}.png");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        let manifest = root.join("assets/easicam.manifest");
        if std::env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("win7") {
            println!("cargo:rustc-link-arg-bin=easicam=/SUBSYSTEM:WINDOWS,6.01");
        }
        println!("cargo:rustc-link-arg-bin=easicam=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=easicam=/MANIFESTINPUT:{}",
            manifest.display()
        );
        let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("easicam-icon.res");
        std::fs::write(&out, icon_res(&root.join("assets/icon"))).expect("write icon resource");
        // link.exe converts .res inputs itself; no rc.exe needed.
        println!("cargo:rustc-link-arg-bin=easicam={}", out.display());
    }
}

/// A compiled resource file holding the PNG icons as RT_ICON 1..n and the
/// RT_GROUP_ICON 1 that Explorer and the window class use.
fn icon_res(dir: &Path) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    let images: Vec<(u32, Vec<u8>)> = ICON_SIZES
        .iter()
        .map(|&size| {
            let path = dir.join(format!("icon-{size}.png"));
            let data = std::fs::read(&path)
                .unwrap_or_else(|e| panic!("{}: {e} (run make-icon.ps1)", path.display()));
            (size, data)
        })
        .collect();

    let mut res = Vec::new();
    // Every .res file starts with an empty entry.
    entry(&mut res, 0, 0, &[]);
    for (n, (_, data)) in images.iter().enumerate() {
        entry(&mut res, RT_ICON, n as u16 + 1, data);
    }
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(images.len() as u16).to_le_bytes());
    for (n, (size, data)) in images.iter().enumerate() {
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        group.extend_from_slice(&[dim, dim, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(data.len() as u32).to_le_bytes());
        group.extend_from_slice(&(n as u16 + 1).to_le_bytes());
    }
    entry(&mut res, RT_GROUP_ICON, 1, &group);
    res
}

/// One RESOURCEHEADER with an ordinal type and name, then the data, DWORD aligned.
fn entry(res: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    let empty = kind == 0;
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    for ordinal in [kind, id] {
        res.extend_from_slice(&if empty { 0u16 } else { 0xFFFF }.to_le_bytes());
        res.extend_from_slice(&ordinal.to_le_bytes());
    }
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    let flags: u16 = if empty { 0 } else { 0x1010 }; // MOVEABLE | DISCARDABLE
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes()); // LANG_NEUTRAL
    res.extend_from_slice(&0u32.to_le_bytes()); // Version
    res.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    res.extend_from_slice(data);
    while !res.len().is_multiple_of(4) {
        res.push(0);
    }
}
