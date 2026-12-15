//! VMFS6 file descriptors (inodes) and resource-file metadata.

use crate::block::BlockId;
use crate::bytes::{le32, le64};
use crate::error::{Result, corrupt};

/// Size of the metadata header that precedes inodes and bitmap entries.
pub const METADATA_HDR_SIZE: usize = 0x1000;
pub const INODE_SIZE: usize = 0x2000;
pub const INODE_MAGIC: u32 = 0x10c0_0001;
/// Number of direct block pointers in an inode.
pub const INODE_BLK_COUNT: usize = 0x140;

const OFS_ID: usize = 0x1000;
const OFS_ID2: usize = 0x1004;
const OFS_NLINK: usize = 0x1008;
const OFS_TYPE: usize = 0x100c;
const OFS_FLAGS: usize = 0x1010;
const OFS_SIZE: usize = 0x1014;
const OFS_BLK_SIZE: usize = 0x101c;
const OFS_BLK_COUNT: usize = 0x1024;
const OFS_MTIME: usize = 0x102c;
const OFS_CTIME: usize = 0x1030;
const OFS_ATIME: usize = 0x1034;
const OFS_UID: usize = 0x1038;
const OFS_GID: usize = 0x103c;
const OFS_MODE: usize = 0x1040;
const OFS_ZLA: usize = 0x1044;
const OFS_TBZ: usize = 0x1048;
const OFS_COW: usize = 0x104c;
pub const OFS_CONTENT: usize = 0x1200;
pub const OFS_BLOCKS: usize = 0x1600;
/// Maximum size of data stored inline in the inode.
pub const INLINE_MAX: usize = OFS_BLOCKS + INODE_BLK_COUNT * 8 - OFS_CONTENT;

/// ZLA values >= this mark the VMFS5/6 "extended" addressing modes.
pub const ZLA_EXT_BASE: u32 = 4301;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Directory,
    File,
    Symlink,
    Meta,
    Rdm,
    Other(u32),
}

impl FileType {
    pub fn from_raw(t: u32) -> Self {
        match t {
            2 => FileType::Directory,
            3 => FileType::File,
            4 => FileType::Symlink,
            5 => FileType::Meta,
            6 => FileType::Rdm,
            o => FileType::Other(o),
        }
    }

    pub fn raw(self) -> u32 {
        match self {
            FileType::Directory => 2,
            FileType::File => 3,
            FileType::Symlink => 4,
            FileType::Meta => 5,
            FileType::Rdm => 6,
            FileType::Other(o) => o,
        }
    }
}

/// How an inode's block list is interpreted ("zero level addressing").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressing {
    /// `blocks[]` holds file blocks directly.
    FileBlocks,
    /// `blocks[]` holds sub-blocks directly.
    SubBlocks,
    /// `blocks[]` holds pointer blocks (in `.sbc.sf`) that hold file blocks.
    Pointer,
    /// `blocks[]` holds pointer blocks that hold pointer blocks that hold
    /// file blocks (VMFS6 double indirection, for very large files).
    DoublePointer,
    /// `blocks[]` holds `.pb2.sf` pointer blocks that hold file blocks.
    Pointer2,
    /// File content is stored inside the inode.
    Inline,
}

#[derive(Debug, Clone)]
pub struct Inode {
    /// Position of this inode on the volume.
    pub pos: u64,
    pub id: u32,
    pub id2: u32,
    pub nlink: u32,
    pub file_type: FileType,
    pub flags: u32,
    pub size: u64,
    pub blk_size: u64,
    pub blk_count: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub atime: u32,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub zla: u32,
    pub tbz: u32,
    pub cow: u32,
    pub rdm_id: u32,
    pub blocks: Vec<BlockId>,
    pub inline: Vec<u8>,
}

impl Inode {
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < INODE_SIZE {
            return Err(corrupt!("short inode buffer"));
        }
        let magic = le32(buf, 0);
        if magic != INODE_MAGIC {
            return Err(corrupt!("bad inode magic {magic:#010x}"));
        }
        let file_type = FileType::from_raw(le32(buf, OFS_TYPE));
        let size = le64(buf, OFS_SIZE);
        let zla = le32(buf, OFS_ZLA);
        let mut inode = Inode {
            pos: le64(buf, 4),
            id: le32(buf, OFS_ID),
            id2: le32(buf, OFS_ID2),
            nlink: le32(buf, OFS_NLINK),
            file_type,
            flags: le32(buf, OFS_FLAGS),
            size,
            blk_size: le64(buf, OFS_BLK_SIZE),
            blk_count: le64(buf, OFS_BLK_COUNT),
            mtime: le32(buf, OFS_MTIME),
            ctime: le32(buf, OFS_CTIME),
            atime: le32(buf, OFS_ATIME),
            uid: le32(buf, OFS_UID),
            gid: le32(buf, OFS_GID),
            mode: le32(buf, OFS_MODE),
            zla,
            tbz: le32(buf, OFS_TBZ),
            cow: le32(buf, OFS_COW),
            rdm_id: 0,
            blocks: Vec::new(),
            inline: Vec::new(),
        };
        if file_type == FileType::Rdm {
            inode.rdm_id = le32(buf, OFS_CONTENT);
        } else if matches!(inode.addressing(), Ok(Addressing::Inline)) {
            // The C implementation copied `size` bytes here unchecked, which
            // overflowed its buffer on corrupt or unexpected inodes.
            let n = usize::try_from(size)
                .ok()
                .filter(|&n| n <= INLINE_MAX)
                .ok_or_else(|| {
                    corrupt!(
                        "inode {:#x}: inline data size {size} exceeds {INLINE_MAX}",
                        inode.id
                    )
                })?;
            inode.inline = buf[OFS_CONTENT..OFS_CONTENT + n].to_vec();
        } else {
            // Read every slot: the C code stopped at the first zero, which
            // silently dropped data that followed a hole in a thin file.
            inode.blocks = (0..INODE_BLK_COUNT)
                .map(|i| BlockId(le64(buf, OFS_BLOCKS + i * 8)))
                .collect();
        }
        Ok(inode)
    }

    pub fn addressing(&self) -> Result<Addressing> {
        let (ext, zla) = if self.zla >= ZLA_EXT_BASE {
            (true, self.zla - ZLA_EXT_BASE)
        } else {
            (false, self.zla)
        };
        Ok(match (zla, ext) {
            (1, _) => Addressing::FileBlocks,
            (2, _) => Addressing::SubBlocks,
            (3, false) => Addressing::Pointer,
            (3, true) => Addressing::DoublePointer,
            (4, true) => Addressing::Inline,
            (5, _) => Addressing::Pointer2,
            _ => {
                return Err(corrupt!(
                    "inode {:#x}: unsupported addressing mode (zla {})",
                    self.id,
                    self.zla
                ));
            }
        })
    }

    /// Mode including the file-type bits (`S_IFDIR`, `S_IFLNK`, `S_IFREG`).
    pub fn full_mode(&self) -> u32 {
        const S_IFMT: u32 = 0o170000;
        if self.mode & S_IFMT != 0 {
            return self.mode;
        }
        self.mode
            | match self.file_type {
                FileType::Directory => 0o040000,
                FileType::Symlink => 0o120000,
                _ => 0o100000,
            }
    }

    pub fn is_dir(&self) -> bool {
        self.file_type == FileType::Directory || self.full_mode() & 0o170000 == 0o040000
    }

    /// Construct the synthetic inode used to bootstrap the FDC resource file.
    pub(crate) fn bootstrap(first_block: BlockId, block_size: u64) -> Self {
        let mut blocks = vec![BlockId(0); INODE_BLK_COUNT];
        blocks[0] = first_block;
        Inode {
            pos: 0,
            id: 0,
            id2: 0,
            nlink: 1,
            file_type: FileType::Meta,
            flags: 0,
            size: block_size,
            blk_size: block_size,
            blk_count: 1,
            mtime: 0,
            ctime: 0,
            atime: 0,
            uid: 0,
            gid: 0,
            mode: 0,
            zla: 1,
            tbz: 0,
            cow: 0,
            rdm_id: 0,
            blocks,
            inline: Vec::new(),
        }
    }
}

/// Header at the start of each resource file (`.fdc.sf`, `.sbc.sf`, ...).
#[derive(Debug, Clone, Copy)]
pub struct BitmapHeader {
    pub items_per_entry: u32,
    pub entries_per_area: u32,
    pub hdr_size: u32,
    pub data_size: u32,
    pub area_size: u32,
    pub total_items: u32,
    pub area_count: u32,
}

/// Size of one bitmap entry (metadata header + bitmap) in a resource file.
pub const BITMAP_ENTRY_SIZE: u64 = 0x2000;

impl BitmapHeader {
    pub fn parse(b: &[u8]) -> Self {
        BitmapHeader {
            items_per_entry: le32(b, 0x0),
            entries_per_area: le32(b, 0x4),
            hdr_size: le32(b, 0x8),
            data_size: le32(b, 0xc),
            area_size: le32(b, 0x10),
            total_items: le32(b, 0x14),
            area_count: le32(b, 0x18),
        }
    }

    pub fn items_per_area(&self) -> u64 {
        u64::from(self.items_per_entry) * u64::from(self.entries_per_area)
    }

    /// Byte offset of an item's data within the resource file.
    ///
    /// All arithmetic is 64-bit: the C implementation computed
    /// `area * area_size` in 32 bits, which wrapped for resource files over
    /// 4 GiB (large datastores) and returned garbage.
    pub fn item_pos(&self, entry: u64, item: u64) -> Result<u64> {
        let ipa = self.items_per_area();
        if ipa == 0 || self.data_size == 0 {
            return Err(corrupt!("resource file has empty geometry: {self:?}"));
        }
        let addr = entry * u64::from(self.items_per_entry) + item;
        let area = addr / ipa;
        Ok(u64::from(self.hdr_size)
            + area * u64::from(self.area_size)
            + u64::from(self.entries_per_area) * BITMAP_ENTRY_SIZE
            + (addr % ipa) * u64::from(self.data_size))
    }

    /// Byte offset of a bitmap entry within the resource file.
    pub fn entry_pos(&self, area: u64, index: u64) -> u64 {
        u64::from(self.hdr_size) + area * u64::from(self.area_size) + index * BITMAP_ENTRY_SIZE
    }
}

/// Summary of a bitmap entry (allocation counters only).
#[derive(Debug, Clone, Copy)]
pub struct BitmapEntry {
    pub magic: u32,
    pub id: u32,
    pub total: u32,
    pub free: u32,
}

impl BitmapEntry {
    pub fn parse(b: &[u8]) -> Self {
        BitmapEntry {
            magic: le32(b, 0),
            id: le32(b, METADATA_HDR_SIZE),
            total: le32(b, METADATA_HDR_SIZE + 4),
            free: le32(b, METADATA_HDR_SIZE + 8),
        }
    }
}
