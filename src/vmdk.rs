//! VMDK descriptor files.
//!
//! On VMFS a virtual disk is usually a small text descriptor (`vm.vmdk`)
//! plus one or more data extents (`vm-flat.vmdk`). Only flat extents can be
//! exported directly; snapshot deltas must be consolidated first.

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtentKind {
    /// Preallocated or thin flat data stored in a VMFS file.
    Vmfs,
    /// Flat data in a regular file, starting at `offset` sectors.
    Flat,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct ExtentLine {
    pub sectors: u64,
    pub kind: ExtentKind,
    pub file: String,
    /// Starting sector within `file`.
    pub offset: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Descriptor {
    pub create_type: String,
    pub parent_hint: Option<String>,
    pub extents: Vec<ExtentLine>,
}

/// Whether a file looks like a text VMDK descriptor.
pub fn is_descriptor(head: &[u8]) -> bool {
    let head = &head[..head.len().min(4096)];
    if head.contains(&0) {
        return false;
    }
    let text = String::from_utf8_lossy(head);
    text.contains("# Disk DescriptorFile")
        || text
            .lines()
            .any(|l| l.trim_start().starts_with("createType"))
}

fn unquote(s: &str) -> &str {
    s.trim().trim_matches('"')
}

pub fn parse(text: &str) -> Result<Descriptor> {
    let mut d = Descriptor::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "createType" => d.create_type = unquote(v).to_owned(),
                "parentFileNameHint" => d.parent_hint = Some(unquote(v).to_owned()),
                _ => {}
            }
            continue;
        }
        let mut parts = line.splitn(3, char::is_whitespace);
        let access = parts.next().unwrap_or("");
        if !matches!(access, "RW" | "RDONLY" | "NOACCESS") {
            continue;
        }
        let bad = || Error::Invalid(format!("unparseable VMDK extent line: {line}"));
        let sectors: u64 = parts.next().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let rest = parts.next().ok_or_else(bad)?.trim();
        let (kind, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let rest = rest.trim();
        let (file, tail) = if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').ok_or_else(bad)?;
            (r[..end].to_owned(), r[end + 1..].trim())
        } else {
            let (f, t) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            (f.to_owned(), t.trim())
        };
        let offset = tail
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let kind = match kind {
            "VMFS" => ExtentKind::Vmfs,
            "FLAT" => ExtentKind::Flat,
            other => ExtentKind::Other(other.to_owned()),
        };
        d.extents.push(ExtentLine {
            sectors,
            kind,
            file,
            offset,
        });
    }
    if d.extents.is_empty() {
        return Err(Error::Invalid("VMDK descriptor lists no extents".into()));
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_esxi_descriptor() {
        let text = r#"# Disk DescriptorFile
version=1
encoding="UTF-8"
CID=fffffffe
parentCID=ffffffff
createType="vmfs"

# Extent description
RW 4194304 VMFS "my vm-flat.vmdk"

# The Disk Data Base
ddb.adapterType = "lsilogic"
"#;
        assert!(is_descriptor(text.as_bytes()));
        let d = parse(text).unwrap();
        assert_eq!(d.create_type, "vmfs");
        assert_eq!(d.extents.len(), 1);
        assert_eq!(d.extents[0].sectors, 4194304);
        assert_eq!(d.extents[0].kind, ExtentKind::Vmfs);
        assert_eq!(d.extents[0].file, "my vm-flat.vmdk");
        assert_eq!(d.parent_hint, None);
    }

    #[test]
    fn parses_snapshot_and_flat_offset() {
        let d = parse("createType=\"seSparse\"\nparentFileNameHint=\"base.vmdk\"\nRW 100 SESPARSE \"x-sesparse.vmdk\"\nRW 8 FLAT \"f.bin\" 16\n").unwrap();
        assert_eq!(d.parent_hint.as_deref(), Some("base.vmdk"));
        assert_eq!(d.extents[0].kind, ExtentKind::Other("SESPARSE".into()));
        assert_eq!(d.extents[1].offset, 16);
        assert!(!is_descriptor(b"\0\0binary"));
    }
}
