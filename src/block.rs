//! VMFS6 64-bit block identifiers.
//!
//! The low 3 bits give the block type; the remaining fields are scattered
//! over the word depending on the type. The bit layouts here match the
//! ones used by the original vmfs6-tools C implementation.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockType {
    /// Unallocated (a hole). Hole!... Where!
    None,
    /// File block (1 MiB on VMFS6).
    File,
    /// Sub-block (64 KiB, stored in `.sbc.sf`).
    Sub,
    /// Pointer block.
    Pointer,
    /// File descriptor (inode, stored in `.fdc.sf`).
    Descriptor,
    /// Secondary pointer block (stored in `.pb2.sf`).
    Pointer2,
    Unknown6,
    /// Large file block (512 MiB). Because VMFS shenanigans.
    LargeFile,
}

/// Size of a large file block.
pub const LFB_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BlockId(pub u64);

impl fmt::Debug for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlockId({:#018x} {:?})", self.0, self.kind())
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind() {
            BlockType::None => write!(f, "none"),
            BlockType::File | BlockType::LargeFile => {
                let t = if self.kind() == BlockType::File {
                    "FB"
                } else {
                    "LFB"
                };
                write!(f, "{t} item={}", self.fb_item())?;
                if self.tbz() {
                    write!(f, " tbz")?;
                }
                Ok(())
            }
            BlockType::Sub => write!(f, "SB entry={} item={}", self.sb_entry(), self.sb_item()),
            BlockType::Pointer => write!(f, "PB entry={} item={}", self.sb_entry(), self.sb_item()),
            BlockType::Descriptor => {
                write!(f, "FD entry={} item={}", self.fd_entry(), self.fd_item())
            }
            BlockType::Pointer2 => {
                write!(f, "PB2 entry={} item={}", self.pb2_entry(), self.pb2_item())
            }
            BlockType::Unknown6 => write!(f, "type6 {:#018x}", self.0),
        }
    }
}

impl BlockId {
    pub fn kind(self) -> BlockType {
        match self.0 & 7 {
            0 => BlockType::None,
            1 => BlockType::File,
            2 => BlockType::Sub,
            3 => BlockType::Pointer,
            4 => BlockType::Descriptor,
            5 => BlockType::Pointer2,
            6 => BlockType::Unknown6,
            _ => BlockType::LargeFile,
        }
    }

    pub fn is_null(self) -> bool {
        self.0 == 0
    }

    // --- File block / large file block ---

    pub fn fb_item(self) -> u64 {
        let v = self.0;
        ((v >> 51) & 0x1ff) | (((v >> 15) & 0x1_ffff) << 9)
    }

    pub fn fb_flags(self) -> u64 {
        (self.0 >> 3) & 7
    }

    /// "To be zeroed": allocated but never written, reads as zeros.
    pub fn tbz(self) -> bool {
        self.fb_flags() & 4 != 0
    }

    pub fn file(item: u64) -> Self {
        BlockId(((item & 0x1ff) << 51) | (((item >> 9) & 0x1_ffff) << 15) | 1)
    }

    pub fn large_file(item: u64) -> Self {
        BlockId(Self::file(item).0 & !7 | 7)
    }

    pub fn with_tbz(self) -> Self {
        BlockId(self.0 | (4 << 3))
    }

    // --- Sub-block (also used to address VMFS6 pointer blocks) ---

    pub fn sb_entry(self) -> u64 {
        (self.0 & 0x3fc0) >> 6
    }

    pub fn sb_item(self) -> u64 {
        ((self.0 >> 56) & 0xff) | (((self.0 & 0x3_c000) >> 14) << 8)
    }

    pub fn sub(entry: u64, item: u64) -> Self {
        BlockId(((entry << 6) & 0x3fc0) | ((item & 0xff) << 56) | (((item >> 8) & 0xf) << 14) | 2)
    }

    /// A pointer block stored in `.sbc.sf` (VMFS6 uses the sub-block allocator).
    pub fn pointer(entry: u64, item: u64) -> Self {
        BlockId(Self::sub(entry, item).0 & !7 | 3)
    }

    // --- File descriptor ---

    pub fn fd_entry(self) -> u64 {
        (self.0 & 0x003f_ffc0) >> 6
    }

    pub fn fd_item(self) -> u64 {
        (self.0 & 0xffc0_0000) >> 22
    }

    pub fn descriptor(entry: u64, item: u64) -> Self {
        BlockId(((entry << 6) & 0x003f_ffc0) | ((item << 22) & 0xffc0_0000) | 4)
    }

    // --- Secondary pointer block ---

    pub fn pb2_entry(self) -> u64 {
        (self.0 & 0x07ff_ffc0) >> 6
    }

    pub fn pb2_item(self) -> u64 {
        (self.0 & 0xf800_0000) >> 27
    }

    pub fn pointer2(entry: u64, item: u64) -> Self {
        BlockId(((entry << 6) & 0x07ff_ffc0) | ((item << 27) & 0xf800_0000) | 5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for item in [0, 1, 511, 512, 0x3ff_ffff, 123_456] {
            let b = BlockId::file(item);
            assert_eq!(b.kind(), BlockType::File);
            assert_eq!(b.fb_item(), item);
            assert!(!b.tbz());
            assert!(b.with_tbz().tbz());
            assert_eq!(b.with_tbz().fb_item(), item);
            assert_eq!(BlockId::large_file(item).fb_item(), item);
        }
        for (e, i) in [(0, 0), (255, 4095), (17, 300)] {
            let b = BlockId::sub(e, i);
            assert_eq!(
                (b.kind(), b.sb_entry(), b.sb_item()),
                (BlockType::Sub, e, i)
            );
            let p = BlockId::pointer(e, i);
            assert_eq!(
                (p.kind(), p.sb_entry(), p.sb_item()),
                (BlockType::Pointer, e, i)
            );
        }
        for (e, i) in [(0, 0), (0xffff, 1023), (5, 9)] {
            let b = BlockId::descriptor(e, i);
            assert_eq!((b.fd_entry(), b.fd_item()), (e, i));
        }
        for (e, i) in [(0, 0), (0x1f_ffff, 31), (3, 4)] {
            let b = BlockId::pointer2(e, i);
            assert_eq!((b.pb2_entry(), b.pb2_item()), (e, i));
        }
    }

    #[test]
    fn matches_c_macros() {
        // VMFS_BLK_FD_BUILD(0, 0, 0) is the root directory.
        assert_eq!(BlockId::descriptor(0, 0).0, 4);
        // VMFS_BLK_FB_BUILD(7, 0) as used for the FDC bootstrap block.
        assert_eq!(BlockId::file(7).0, (7u64 << 51) | 1);
    }
}
//might actually throw a good comment in here, but I don't want to. This is a good place for a comment, but I don't want to write one.
