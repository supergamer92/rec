//! Gives rec.exe its icon, its version details (what Explorer's Properties and
//! Task Manager show) and its manifest, without needing the Windows SDK's resource
//! compiler: the compiled resource file is small enough to write out here, and the
//! linker takes it as it is.

use std::path::PathBuf;

/// A resource type or name that's a number.
fn ordinal(id: u16) -> [u8; 4] {
    let id = id.to_le_bytes();
    [0xFF, 0xFF, id[0], id[1]]
}

/// One entry of a .res file: its header, then the data, each padded to four bytes.
fn resource(out: &mut Vec<u8>, kind: u16, name: u16, language: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&ordinal(kind));
    out.extend_from_slice(&ordinal(name));
    out.extend_from_slice(&0u32.to_le_bytes()); // data version
    out.extend_from_slice(&0x1030u16.to_le_bytes()); // moveable, pure, discardable
    out.extend_from_slice(&language.to_le_bytes());
    out.extend_from_slice(&[0; 8]); // version, characteristics
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(4) * 4, 0);
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// A block of the version resource: length, value length, type, key, value,
/// children, with the value and each child starting on a four-byte boundary.
fn block(key: &str, value: &[u8], value_len: u16, text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0u8; 2];
    b.extend_from_slice(&value_len.to_le_bytes());
    b.extend_from_slice(&(text as u16).to_le_bytes());
    b.extend_from_slice(&utf16(key));
    b.resize(b.len().div_ceil(4) * 4, 0);
    b.extend_from_slice(value);
    for child in children {
        b.resize(b.len().div_ceil(4) * 4, 0);
        b.extend_from_slice(child);
    }
    let len = (b.len() as u16).to_le_bytes();
    b[..2].copy_from_slice(&len);
    b
}

fn version_info(version: [u16; 4], text: &str) -> Vec<u8> {
    let mut fixed = Vec::new();
    let (ms, ls) = ((version[0] as u32) << 16 | version[1] as u32, (version[2] as u32) << 16 | version[3] as u32);
    // Signature, structure version, file version, product version, flags mask,
    // flags, OS (NT, 32-bit API), type (application), subtype, date.
    for v in [0xFEEF_04BDu32, 0x0001_0000, ms, ls, ms, ls, 0x3F, 0, 0x0004_0004, 1, 0, 0, 0] {
        fixed.extend_from_slice(&v.to_le_bytes());
    }
    let string = |key: &str, value: &str| {
        let v = utf16(value);
        block(key, &v, (v.len() / 2) as u16, true, &[])
    };
    let strings = [
        string("CompanyName", "Rec"),
        string("FileDescription", "Rec"),
        string("FileVersion", text),
        string("InternalName", "rec"),
        string("LegalCopyright", "Copyright (c) the Rec authors"),
        string("OriginalFilename", "rec.exe"),
        string("ProductName", "Rec"),
        string("ProductVersion", text),
    ];
    // US English, Unicode.
    let table = block("040904B0", &[], 0, true, &strings);
    let translation = block("Translation", &[0x09, 0x04, 0xB0, 0x04], 4, false, &[]);
    block(
        "VS_VERSION_INFO",
        &fixed,
        fixed.len() as u16,
        false,
        &[block("StringFileInfo", &[], 0, true, &[table]), block("VarFileInfo", &[], 0, true, &[translation])],
    )
}

fn manifest(version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <assemblyIdentity type="win32" name="Rec" version="{version}" processorArchitecture="*"/>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </asmv3:windowsSettings>
  </asmv3:application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#
    )
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/logo/rec.ico");
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    if env("CARGO_CFG_TARGET_OS") != "windows" || env("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let text = env("CARGO_PKG_VERSION");
    let mut version = [0u16; 4];
    for (to, part) in version.iter_mut().zip(text.split(['.', '-', '+'])) {
        *to = part.parse().unwrap_or(0);
    }
    let four = format!("{}.{}.{}.{}", version[0], version[1], version[2], version[3]);

    let mut res = Vec::new();
    // Every .res file opens with an empty entry.
    resource(&mut res, 0, 0, 0, &[]);

    // The icon: each picture on its own, then the group that lists them.
    match std::fs::read("assets/logo/rec.ico") {
        Ok(ico) => {
            let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
            let mut group = vec![0, 0, 1, 0];
            group.extend_from_slice(&(count as u16).to_le_bytes());
            for i in 0..count {
                let entry = &ico[6 + 16 * i..][..16];
                let len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
                let at = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
                let id = i as u16 + 1;
                resource(&mut res, 3, id, 0x0409, &ico[at..at + len]);
                group.extend_from_slice(&entry[..12]);
                group.extend_from_slice(&id.to_le_bytes());
            }
            resource(&mut res, 14, 1, 0x0409, &group);
        }
        Err(e) => println!("cargo:warning=no icon in rec.exe: assets/logo/rec.ico: {e}"),
    }
    resource(&mut res, 16, 1, 0x0409, &version_info(version, &four));
    resource(&mut res, 24, 1, 0x0409, manifest(&four).as_bytes());

    let path = PathBuf::from(env("OUT_DIR")).join("rec.res");
    std::fs::write(&path, res).expect("writing the resource file");
    println!("cargo:rustc-link-arg-bins={}", path.display());
    // The manifest is in the resources: the linker mustn't add one of its own.
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
}
