//! VMFS6 directories and path resolution.
//! This is a very important part of the filesystem, and it is also a very confusing part of the filesystem. The directory format is very strange, and the path resolution is even stranger. But this is where the magic happens, and this is where the fun begins.
use std::collections::VecDeque;

use crate::block::BlockId;
use crate::bytes::{cstr, le32};
use crate::error::{Error, Result};
use crate::fs::Filesystem;
use crate::inode::{FileType, Inode};

pub const DIRENT_SIZE: usize = 0x120;
/// "." and ".." live in the directory header area.
const DOT_ENTRIES_OFS: usize = 0x3b8;
/// Per-page allocation nibbles.
const PAGE_MAP_OFS: usize = 0x10040;
/// Regular entries start here, 14 per 4 KiB page after a 0x40-byte page header.
const PAGES_OFS: usize = 0x11000;
const PAGE_SIZE: usize = 0x1000;
const PAGE_HDR: usize = 0x40;
const ENTRIES_PER_PAGE: usize = PAGE_SIZE / DIRENT_SIZE;
const MAX_DIR_SIZE: u64 = 1 << 30;
const MAX_SYMLINKS: u32 = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub file_type: FileType,
    pub block_id: BlockId,
    pub record_id: u32,
}

/// Parse the entries of a directory file.
///
/// Every offset is checked against the directory size; the C version could
/// run past its buffers on directories with unexpected page maps.
pub fn parse_dir(data: &[u8]) -> Vec<DirEntry> {
    let page_map_len = data.len().div_ceil(2 * PAGE_SIZE);
    let page_map = data.get(PAGE_MAP_OFS..PAGE_MAP_OFS + page_map_len);
    let mut out = Vec::new();
    for pos in 0usize.. {
        let (page, off) = if pos < 2 {
            (0, DOT_ENTRIES_OFS + pos * DIRENT_SIZE)
        } else {
            let k = (pos - 2) / ENTRIES_PER_PAGE;
            (
                k,
                PAGES_OFS + k * PAGE_SIZE + PAGE_HDR + ((pos - 2) % ENTRIES_PER_PAGE) * DIRENT_SIZE,
            )
        };
        let Some(raw) = data.get(off..off + DIRENT_SIZE) else {
            break;
        };
        if let Some(map) = page_map {
            let p = page + 1;
            if let Some(&byte) = map.get(p / 2) {
                let nibble = if p % 2 == 0 { byte >> 4 } else { byte & 0xf };
                if nibble & 0x8 != 0 {
                    break;
                }
                if nibble & 0x1 == 0 {
                    continue;
                }
            }
        }
        let block_id = BlockId(u64::from(le32(raw, 4)));
        if block_id.is_null() {
            continue;
        }
        out.push(DirEntry {
            file_type: FileType::from_raw(le32(raw, 0)),
            block_id,
            record_id: le32(raw, 8),
            name: cstr(&raw[24..24 + 128]),
        });
    }
    out
}

fn components(path: &str) -> impl Iterator<Item = String> + '_ {
    path.split('/').filter(|c| !c.is_empty()).map(str::to_owned)
}

impl Filesystem {
    pub fn read_dir(&self, dir: &Inode) -> Result<Vec<DirEntry>> {
        if !dir.is_dir() {
            return Err(Error::NotADirectory(format!("inode {:#x}", dir.id)));
        }
        Ok(parse_dir(&self.read_all(dir, MAX_DIR_SIZE)?))
    }

    pub fn read_link(&self, link: &Inode) -> Result<String> {
        let data = self.read_all(link, 64 * 1024)?;
        Ok(cstr(&data))
    }

    /// Resolve a path (always relative to the root directory).
    ///
    /// Symlinks in intermediate components are always followed; the final
    /// component is followed only if `follow` is set.
    pub fn lookup(&self, path: &str, follow: bool) -> Result<Inode> {
        let root = self.root()?;
        let mut cur = root.clone();
        let mut todo: VecDeque<String> = components(path).collect();
        let mut walked: Vec<String> = Vec::new();
        let mut links = 0;
        while let Some(name) = todo.pop_front() {
            if !cur.is_dir() {
                return Err(Error::NotADirectory(format!("/{}", walked.join("/"))));
            }
            let entry = self
                .read_dir(&cur)?
                .into_iter()
                .find(|e| e.name == name)
                .ok_or_else(|| {
                    Error::NotFound(format!(
                        "/{}",
                        [walked.join("/"), name.clone()]
                            .join("/")
                            .trim_start_matches('/')
                    ))
                })?;
            let child = self.inode(entry.block_id)?;
            if child.file_type == FileType::Symlink && (follow || !todo.is_empty()) {
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(Error::Invalid(format!(
                        "too many levels of symbolic links: {path}"
                    )));
                }
                let target = self.read_link(&child)?;
                if target.starts_with('/') {
                    cur = root.clone();
                    walked.clear();
                }
                for c in components(&target).collect::<Vec<_>>().into_iter().rev() {
                    todo.push_front(c);
                }
                continue;
            }
            walked.push(name);
            cur = child;
        }
        Ok(cur)
    }
}
//what do you think everything is going to be sarcastic?
