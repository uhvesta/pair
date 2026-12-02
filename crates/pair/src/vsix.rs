//! The VS Code extension, packaged as a `.vsix` by `pair` itself.
//!
//! The extension is two plain files (no build step), compiled into this
//! binary, so `pair setup` can install the matching extension without
//! Node.js or `vsce`. A VSIX is a zip with a manifest; entries are stored
//! uncompressed, which VS Code accepts.

use serde_json::Value;

const PACKAGE_JSON: &str = include_str!("../../../editors/vscode/package.json");
const EXTENSION_JS: &str = include_str!("../../../editors/vscode/extension.js");
const README: &str = include_str!("../../../editors/vscode/README.md");

/// `publisher.name`, as `code --install-extension` and `--list-extensions` name it.
pub fn id() -> String {
    let p = package();
    format!("{}.{}", p["publisher"].as_str().unwrap_or("uhvesta"), p["name"].as_str().unwrap_or("pair"))
}

pub fn version() -> String {
    package()["version"].as_str().unwrap_or("0.0.0").to_string()
}

fn package() -> Value {
    serde_json::from_str(PACKAGE_JSON).expect("editors/vscode/package.json is valid JSON")
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn manifest() -> String {
    let p = package();
    let s = |k: &str| xml(p[k].as_str().unwrap_or(""));
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011" xmlns:d="http://schemas.microsoft.com/developer/vsx-schema-design/2011">
  <Metadata>
    <Identity Language="en-US" Id="{name}" Version="{version}" Publisher="{publisher}" />
    <DisplayName>{display}</DisplayName>
    <Description xml:space="preserve">{description}</Description>
    <Categories>AI,Other</Categories>
    <GalleryFlags>Public</GalleryFlags>
    <Properties>
      <Property Id="Microsoft.VisualStudio.Code.Engine" Value="{engine}" />
      <Property Id="Microsoft.VisualStudio.Code.ExtensionKind" Value="workspace" />
    </Properties>
  </Metadata>
  <Installation>
    <InstallationTarget Id="Microsoft.VisualStudio.Code" />
  </Installation>
  <Dependencies />
  <Assets>
    <Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true" />
    <Asset Type="Microsoft.VisualStudio.Services.Content.Details" Path="extension/README.md" Addressable="true" />
  </Assets>
</PackageManifest>
"#,
        name = s("name"),
        version = s("version"),
        publisher = s("publisher"),
        display = s("displayName"),
        description = s("description"),
        engine = xml(p["engines"]["vscode"].as_str().unwrap_or("*")),
    )
}

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension=".json" ContentType="application/json" /><Default Extension=".js" ContentType="application/javascript" /><Default Extension=".md" ContentType="text/markdown" /><Default Extension=".vsixmanifest" ContentType="text/xml" /></Types>
"#;

/// The extension as a `.vsix` file's bytes.
pub fn build() -> Vec<u8> {
    let manifest = manifest();
    zip(&[
        ("extension.vsixmanifest", manifest.as_bytes()),
        ("[Content_Types].xml", CONTENT_TYPES.as_bytes()),
        ("extension/package.json", PACKAGE_JSON.as_bytes()),
        ("extension/extension.js", EXTENSION_JS.as_bytes()),
        ("extension/README.md", README.as_bytes()),
    ])
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (!(crc & 1)).wrapping_add(1));
        }
    }
    !crc
}

/// A zip archive of stored (uncompressed) entries, dated 1980-01-01 so the
/// bytes depend only on the contents.
fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    const DATE: u16 = 0x21; // 1980-01-01
    const UTF8: u16 = 0x0800;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;
        let name = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        for v in [20u16, UTF8, 0, 0, DATE] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in [crc, size, size] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        for v in [20u16, 20, UTF8, 0, 0, DATE] {
            central.extend_from_slice(&v.to_le_bytes());
        }
        for v in [crc, size, size] {
            central.extend_from_slice(&v.to_le_bytes());
        }
        for v in [name.len() as u16, 0, 0, 0, 0] {
            central.extend_from_slice(&v.to_le_bytes());
        }
        central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    let n = files.len() as u16;
    for v in [0u16, 0, n, n] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(b: &[u8], i: usize) -> usize {
        u16::from_le_bytes([b[i], b[i + 1]]) as usize
    }
    fn u32_at(b: &[u8], i: usize) -> usize {
        u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize
    }

    /// Read the archive back through its central directory.
    fn unzip(b: &[u8]) -> Vec<(String, Vec<u8>)> {
        let eocd = b.len() - 22;
        assert_eq!(u32_at(b, eocd), 0x0605_4b50);
        let (n, mut at) = (u16_at(b, eocd + 10), u32_at(b, eocd + 16));
        let mut files = vec![];
        for _ in 0..n {
            assert_eq!(u32_at(b, at), 0x0201_4b50);
            let (crc, size, name_len, local) =
                (u32_at(b, at + 16), u32_at(b, at + 24), u16_at(b, at + 28), u32_at(b, at + 42));
            let name = String::from_utf8(b[at + 46..at + 46 + name_len].to_vec()).unwrap();
            assert_eq!(u32_at(b, local), 0x0403_4b50);
            let data_at = local + 30 + u16_at(b, local + 26) + u16_at(b, local + 28);
            let data = b[data_at..data_at + size].to_vec();
            assert_eq!(crc32(&data) as usize, crc, "{name}");
            files.push((name, data));
            at += 46 + name_len;
        }
        files
    }

    #[test]
    fn crc32_matches_the_standard() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn vsix_holds_the_extension() {
        let bytes = build();
        assert_eq!(bytes, build(), "deterministic");
        let files = unzip(&bytes);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "extension.vsixmanifest",
                "[Content_Types].xml",
                "extension/package.json",
                "extension/extension.js",
                "extension/README.md"
            ]
        );
        assert_eq!(files[3].1, EXTENSION_JS.as_bytes());
        let m = String::from_utf8(files[0].1.clone()).unwrap();
        assert!(m.contains(&format!(r#"Id="pair" Version="{}" Publisher="uhvesta""#, version())), "{m}");
        assert_eq!(id(), "uhvesta.pair");
    }
}
