//! The VMFS6 filesystem: resource files, inode lookup and block mapping.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::block::{BlockId, BlockType, LFB_SIZE};
use crate::bytes::{cstr, get_le64, le32, le64, uuid};
use crate::device::Lvm;
use crate::error::{Error, Result, corrupt};
use crate::inode::{
    Addressing, BITMAP_ENTRY_SIZE, BitmapEntry, BitmapHeader, FileType, INODE_BLK_COUNT,
    INODE_SIZE, Inode, METADATA_HDR_SIZE,
};

pub const FSINFO_POS: u64 = 0x20_0000;
pub const FSINFO_MAGIC: u32 = 0x2fab_f15e;
pub const FSINFO_MAGIC_L: u32 = 0x2fab_f15f;
const HB_BASE: u64 = 0x30_0000;
const HB_SIZE: u64 = 0x1000;
const HB_NUM: u64 = 1024;
/// Largest resource item (pointer block, sub-block, inode) we will read.
const MAX_ITEM_SIZE: u32 = 16 << 20;
const PB_CACHE_ENTRIES: usize = 512;

#[derive(Debug, Clone)]
pub struct FsInfo {
    pub magic: u32,
    pub vol_version: u32,
    pub version: u8,
    pub uuid: [u8; 16],
    pub mode: u32,
    pub label: String,
    pub block_size: u64,
    pub subblock_size: u32,
    pub ctime: u32,
    pub lvm_uuid: [u8; 16],
    pub fdc_header_size: u32,
    pub fdc_bitmap_count: u32,
}

impl FsInfo {
    fn parse(b: &[u8]) -> Result<Self> {
        let magic = le32(b, 0);
        if magic != FSINFO_MAGIC && magic != FSINFO_MAGIC_L {
            return Err(corrupt!("bad filesystem header magic {magic:#010x}"));
        }
        Ok(FsInfo {
            magic,
            vol_version: le32(b, 4),
            version: b[8],
            uuid: uuid(b, 9),
            mode: le32(b, 25),
            label: cstr(&b[29..157]),
            block_size: le64(b, 161),
            ctime: le32(b, 169),
            lvm_uuid: uuid(b, 177),
            fdc_header_size: le32(b, 209),
            fdc_bitmap_count: le32(b, 213),
            subblock_size: le32(b, 217),
        })
    }
}

/// A resource ("system") file such as `.fdc.sf`.
#[derive(Debug, Clone)]
pub struct ResourceFile {
    pub name: &'static str,
    pub header: BitmapHeader,
    pub inode: Inode,
}

impl ResourceFile {
    /// Size of one item (inode, pointer block or sub-block) in bytes.
    ///
    /// The value comes straight from the on-disk header, so it is checked
    /// here, once, before anything divides by it or allocates it.
    pub fn item_size(&self) -> Result<u64> {
        let size = self.header.data_size;
        if size == 0 || size > MAX_ITEM_SIZE {
            return Err(corrupt!("{}: unreasonable item size {size}", self.name));
        }
        Ok(u64::from(size))
    }

    /// Number of block pointers in one pointer block of this file.
    fn pointers_per_block(&self) -> Result<u64> {
        let per = self.item_size()? / 8;
        if per == 0 {
            return Err(corrupt!("{}: pointer blocks hold no pointers", self.name));
        }
        Ok(per)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Res {
    Sbc,
    Pb2,
}

/// Where a range of a file's bytes comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Run {
    /// Unallocated or to-be-zeroed: reads as zeros.
    Hole,
    /// Stored on the logical volume at this byte offset.
    Volume(u64),
    /// Stored inside the inode at this offset.
    Inline(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    pub run: Run,
    pub len: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Usage {
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub total_inodes: u64,
    pub free_inodes: u64,
}

#[derive(Default)]
struct ItemCache {
    map: HashMap<(Res, u64, u64), Arc<[u8]>>,
    order: VecDeque<(Res, u64, u64)>,
}

pub struct Filesystem {
    lvm: Lvm,
    pub info: FsInfo,
    fdc: ResourceFile,
    sbc: Option<ResourceFile>,
    pb2: Option<ResourceFile>,
    fbb: Option<ResourceFile>,
    pbc: Option<ResourceFile>,
    cache: Mutex<ItemCache>,
}

impl std::fmt::Debug for Filesystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Filesystem")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl Filesystem {
    /// Open a VMFS6 filesystem from one or more extents.
    pub fn open<P: AsRef<Path>>(paths: &[P], allow_missing_extents: bool) -> Result<Self> {
        let lvm = Lvm::open(paths, allow_missing_extents)?;
        let mut buf = [0u8; 512];
        lvm.read_at(FSINFO_POS, &mut buf)?;
        let info = FsInfo::parse(&buf)?;
        if info.lvm_uuid != lvm.uuid {
            return Err(corrupt!(
                "filesystem does not belong to the underlying logical volume"
            ));
        }
        let bs = info.block_size;
        if !bs.is_power_of_two() || !(4096..=(1 << 30)).contains(&bs) {
            return Err(corrupt!("unsupported file block size {bs}"));
        }

        // The FDC starts at the first block after the heartbeat region. Its
        // first block is enough to read the root directory, which in turn
        // lets us find the real resource files.
        let fdc_base = ((HB_BASE + HB_NUM * HB_SIZE) / bs).max(1);
        let boot = Inode::bootstrap(BlockId::file(fdc_base), bs);
        let mut fs = Filesystem {
            lvm,
            info,
            fdc: ResourceFile {
                name: ".fdc.sf",
                header: BitmapHeader::parse(&[0; 32]),
                inode: boot,
            },
            sbc: None,
            pb2: None,
            fbb: None,
            pbc: None,
            cache: Mutex::new(ItemCache::default()),
        };
        fs.fdc.header = fs.read_resource_header(&fs.fdc.inode)?;

        let root = fs.root()?;
        let entries = fs.read_dir(&root)?;
        let find = |name: &str| entries.iter().find(|e| e.name == name).map(|e| e.block_id);

        // Order matters: later files may be addressed through earlier ones.
        for name in [".pb2.sf", ".sbc.sf", ".fdc.sf", ".fbb.sf", ".pbc.sf"] {
            let Some(id) = find(name) else { continue };
            let inode = fs.inode(id)?;
            let header = fs.read_resource_header(&inode)?;
            let rf = |name| {
                Some(ResourceFile {
                    name,
                    header,
                    inode,
                })
            };
            match name {
                ".pb2.sf" => fs.pb2 = rf(".pb2.sf"),
                ".sbc.sf" => fs.sbc = rf(".sbc.sf"),
                ".fdc.sf" => fs.fdc = rf(".fdc.sf").unwrap(),
                ".fbb.sf" => fs.fbb = rf(".fbb.sf"),
                _ => fs.pbc = rf(".pbc.sf"),
            }
            fs.cache.lock().unwrap().map.clear();
            fs.cache.lock().unwrap().order.clear();
        }
        Ok(fs)
    }

    fn read_resource_header(&self, inode: &Inode) -> Result<BitmapHeader> {
        let mut buf = [0u8; 32];
        if self.read_at(inode, 0, &mut buf)? != buf.len() {
            return Err(corrupt!("resource file {:#x} is too short", inode.id));
        }
        Ok(BitmapHeader::parse(&buf))
    }

    pub fn lvm(&self) -> &Lvm {
        &self.lvm
    }

    pub fn resource_files(&self) -> Vec<&ResourceFile> {
        [
            Some(&self.fdc),
            self.sbc.as_ref(),
            self.pb2.as_ref(),
            self.fbb.as_ref(),
            self.pbc.as_ref(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn res(&self, r: Res) -> Result<&ResourceFile> {
        match r {
            Res::Sbc => self
                .sbc
                .as_ref()
                .ok_or_else(|| corrupt!("sub-block resource file (.sbc.sf) not found")),
            Res::Pb2 => self
                .pb2
                .as_ref()
                .ok_or_else(|| corrupt!("pointer-block resource file (.pb2.sf) not found")),
        }
    }

    /// Read one item (inode, pointer block or sub-block) from a resource file.
    fn read_item(&self, r: Res, entry: u64, item: u64) -> Result<Arc<[u8]>> {
        let key = (r, entry, item);
        if let Some(b) = self.cache.lock().unwrap().map.get(&key) {
            return Ok(b.clone());
        }
        let rf = self.res(r)?;
        let size = rf.item_size()?;
        let pos = rf.header.item_pos(entry, item)?;
        let mut buf = vec![0u8; size as usize];
        let n = self.read_at(&rf.inode, pos, &mut buf)?;
        if n != buf.len() {
            return Err(corrupt!(
                "{}: item (entry {entry}, item {item}) at {pos:#x} is past the end of the file",
                rf.name
            ));
        }
        let buf: Arc<[u8]> = buf.into();
        let mut c = self.cache.lock().unwrap();
        if c.order.len() >= PB_CACHE_ENTRIES
            && let Some(old) = c.order.pop_front()
        {
            c.map.remove(&old);
        }
        c.order.push_back(key);
        c.map.insert(key, buf.clone());
        Ok(buf)
    }

    /// Look up an inode by its file-descriptor block id.
    pub fn inode(&self, id: BlockId) -> Result<Inode> {
        if id.kind() != BlockType::Descriptor {
            return Err(corrupt!("{id:?} is not a file descriptor"));
        }
        let rf = &self.fdc;
        let pos = rf.header.item_pos(id.fd_entry(), id.fd_item())?;
        let mut buf = vec![0u8; INODE_SIZE];
        if self.read_at(&rf.inode, pos, &mut buf)? != INODE_SIZE {
            return Err(corrupt!("inode {id:?} is past the end of the FDC"));
        }
        Inode::parse(&buf).map_err(|e| corrupt!("inode {:#x}: {e}", id.0))
    }

    pub fn root(&self) -> Result<Inode> {
        self.inode(BlockId::descriptor(0, 0))
    }

    fn pointer(buf: &[u8], index: u64) -> Result<BlockId> {
        usize::try_from(index)
            .ok()
            .and_then(|i| get_le64(buf, i.checked_mul(8)?))
            .map(BlockId)
            .ok_or_else(|| corrupt!("pointer index {index} out of range"))
    }

    fn direct(inode: &Inode, index: u64) -> Result<BlockId> {
        if index >= INODE_BLK_COUNT as u64 {
            return Err(corrupt!(
                "inode {:#x}: block index {index} beyond the {INODE_BLK_COUNT} direct slots (zla {})",
                inode.id,
                inode.zla
            ));
        }
        Ok(inode
            .blocks
            .get(index as usize)
            .copied()
            .unwrap_or_default())
    }

    /// Find the block holding file offset `pos`.
    ///
    /// Returns the block id and, for holes, the file offset where the hole
    /// is known to end (so callers can skip large unallocated regions of
    /// thin-provisioned disks without walking every block).
    fn resolve(&self, inode: &Inode, pos: u64) -> Result<(BlockId, u64)> {
        let bs = inode.blk_size;
        let idx = pos / bs;
        let end = |blocks: u64| blocks.saturating_mul(bs);
        match inode.addressing()? {
            Addressing::FileBlocks | Addressing::SubBlocks => {
                Ok((Self::direct(inode, idx)?, end(idx + 1)))
            }
            Addressing::Pointer | Addressing::Pointer2 => {
                let r = match inode.addressing()? {
                    Addressing::Pointer => Res::Sbc,
                    _ => Res::Pb2,
                };
                let per = self.res(r)?.pointers_per_block()?;
                let (pbi, sub) = (idx / per, idx % per);
                let pb = Self::direct(inode, pbi)?;
                if pb.is_null() {
                    return Ok((pb, end((pbi + 1) * per)));
                }
                let buf = match r {
                    Res::Pb2 => self.read_item(r, pb.pb2_entry(), pb.pb2_item())?,
                    _ => self.read_item(r, pb.sb_entry(), pb.sb_item())?,
                };
                Ok((Self::pointer(&buf, sub)?, end(idx + 1)))
            }
            Addressing::DoublePointer => {
                let per = self.res(Res::Sbc)?.pointers_per_block()?;
                let per2 = per * per; // per <= 2^21: cannot overflow
                let (pri, rem) = (idx / per2, idx % per2);
                let (sec, sub) = (rem / per, rem % per);
                let p = Self::direct(inode, pri)?;
                if p.is_null() {
                    // The C code returned EINVAL here, failing reads of
                    // sparse regions in very large thin disks.
                    return Ok((p, end((pri + 1) * per2)));
                }
                let buf = self.read_item(Res::Sbc, p.sb_entry(), p.sb_item())?;
                let s = Self::pointer(&buf, sec)?;
                if s.is_null() {
                    return Ok((s, end(pri * per2 + (sec + 1) * per)));
                }
                let buf = self.read_item(Res::Sbc, s.sb_entry(), s.sb_item())?;
                Ok((Self::pointer(&buf, sub)?, end(idx + 1)))
            }
            Addressing::Inline => Err(corrupt!("inline inode has no blocks")),
        }
    }

    /// Map file offset `pos` to where its data lives.
    pub fn map(&self, inode: &Inode, pos: u64) -> Result<Mapping> {
        self.map_depth(inode, pos, 0)
    }

    fn map_depth(&self, inode: &Inode, pos: u64, depth: u32) -> Result<Mapping> {
        if pos >= inode.size {
            return Err(Error::Invalid(format!(
                "offset {pos} is past end of file ({})",
                inode.size
            )));
        }
        if inode.file_type == FileType::Rdm {
            return Err(Error::Unsupported(
                "raw device mapping (RDM) files have no data on the datastore".into(),
            ));
        }
        let file_left = inode.size - pos;
        if inode.addressing()? == Addressing::Inline {
            return Ok(Mapping {
                run: Run::Inline(pos as usize),
                len: file_left,
            });
        }
        if inode.blk_size == 0 {
            return Err(corrupt!("inode {:#x} has block size 0", inode.id));
        }
        let (b, hole_end) = self.resolve(inode, pos)?;
        let in_block = inode.blk_size - pos % inode.blk_size;

        if b.kind() == BlockType::None || b.tbz() {
            let len = hole_end.saturating_sub(pos).max(1).min(file_left);
            return Ok(Mapping {
                run: Run::Hole,
                len,
            });
        }

        let bs = self.info.block_size;
        let volume_run = |item: u64, unit: u64| -> Result<Mapping> {
            let off = pos % unit;
            let start = item.checked_mul(bs).and_then(|s| s.checked_add(off));
            let start = start.ok_or_else(|| corrupt!("{b:?} is out of range"))?;
            Ok(Mapping {
                run: Run::Volume(start),
                len: (unit - off).min(in_block).min(file_left),
            })
        };
        match b.kind() {
            // The C implementation reads PB2-typed pointers as file blocks.
            BlockType::File | BlockType::Pointer2 => volume_run(b.fb_item(), bs),
            BlockType::LargeFile => volume_run(b.fb_item(), LFB_SIZE),
            BlockType::Sub => {
                if depth >= 2 {
                    return Err(corrupt!("sub-block nesting too deep"));
                }
                let rf = self.res(Res::Sbc)?;
                let sbs = rf.item_size()?;
                let off = pos % sbs;
                let rpos = rf.header.item_pos(b.sb_entry(), b.sb_item())? + off;
                let len = (sbs - off).min(in_block).min(file_left);
                let mut m = self.map_depth(&rf.inode, rpos, depth + 1)?;
                m.len = m.len.min(len);
                Ok(m)
            }
            _ => Err(corrupt!(
                "inode {:#x}: unexpected data block {b:?} at offset {pos}",
                inode.id
            )),
        }
    }

    /// Read file data at `pos`. Returns the number of bytes read, which is
    /// short only at end of file.
    pub fn read_at(&self, inode: &Inode, mut pos: u64, buf: &mut [u8]) -> Result<usize> {
        let mut done = 0;
        while done < buf.len() && pos < inode.size {
            let m = self.map(inode, pos)?;
            let n = (m.len.min((buf.len() - done) as u64)) as usize;
            let out = &mut buf[done..done + n];
            match m.run {
                Run::Hole => out.fill(0),
                Run::Volume(v) => self.lvm.read_at(v, out)?,
                Run::Inline(o) => out.copy_from_slice(
                    inode
                        .inline
                        .get(o..o + n)
                        .ok_or_else(|| corrupt!("inline data out of range"))?,
                ),
            }
            done += n;
            pos += n as u64;
        }
        Ok(done)
    }

    /// Read a whole (small) file into memory.
    pub fn read_all(&self, inode: &Inode, limit: u64) -> Result<Vec<u8>> {
        if inode.size > limit {
            return Err(corrupt!(
                "file {:#x} is unexpectedly large ({} bytes)",
                inode.id,
                inode.size
            ));
        }
        let mut buf = vec![0u8; inode.size as usize];
        let n = self.read_at(inode, 0, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Block and inode usage, from the allocation bitmaps.
    pub fn usage(&self) -> Result<Usage> {
        let count = |rf: Option<&ResourceFile>| -> Result<(u64, u64)> {
            let Some(rf) = rf else { return Ok((0, 0)) };
            let h = &rf.header;
            let (mut total, mut free) = (0u64, 0u64);
            let mut buf = vec![0u8; METADATA_HDR_SIZE + 16];
            'outer: for area in 0..u64::from(h.area_count) {
                for i in 0..u64::from(h.entries_per_area) {
                    let pos = h.entry_pos(area, i);
                    if pos + BITMAP_ENTRY_SIZE > rf.inode.size {
                        break 'outer;
                    }
                    self.read_at(&rf.inode, pos, &mut buf)?;
                    let e = BitmapEntry::parse(&buf);
                    if e.magic == 0 {
                        break 'outer;
                    }
                    total += u64::from(e.total);
                    free += u64::from(e.free.min(e.total));
                    if total >= u64::from(h.total_items) {
                        break 'outer;
                    }
                }
            }
            Ok((total, free))
        };
        let (total_blocks, free_blocks) = count(self.fbb.as_ref())?;
        let (total_inodes, free_inodes) = count(Some(&self.fdc))?;
        Ok(Usage {
            block_size: self.info.block_size,
            total_blocks,
            free_blocks,
            total_inodes,
            free_inodes,
        })
    }
}
