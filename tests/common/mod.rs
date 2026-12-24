//! Builds synthetic VMFS6 images for tests.
//! Overall not recommended for production use, but useful for generating test images with known contents.
//! The layout follows the structures used by the original C vmfs6-tools
//! (which were reverse-engineered from real ESXi datastores). The images are
//! sparse files, so multi-gigabyte volumes cost almost no disk space.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use vmfs6::block::BlockId;

pub const BS: u64 = 1 << 20;
pub const SBS: u64 = 64 << 10;
pub const SEG: u64 = 256 << 20;
const VOL_OFF: u64 = 0x10_0000;
const DATA_OFF: u64 = 0x100_0000;
const ENTRY: u64 = 0x2000;
pub const LVM_UUID: [u8; 16] = *b"LVMUUID-test-123";
pub const FS_UUID: [u8; 16] = *b"FSUUID--test-456";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Partition {
    Raw,
    Mbr,
    Gpt,
}

#[derive(Clone, Copy)]
struct Layout {
    ipe: u64,
    epa: u64,
    hdr: u64,
    data: u64,
    areas: u64,
    total: u64,
    magic: u32,
}

impl Layout {
    fn area_size(&self) -> u64 {
        self.epa * ENTRY + self.ipe * self.data
    }
    fn size(&self) -> u64 {
        self.hdr + self.areas * self.area_size()
    }
    fn item_pos(&self, entry: u64, item: u64) -> u64 {
        let ipa = self.ipe * self.epa;
        let addr = entry * self.ipe + item;
        self.hdr + (addr / ipa) * self.area_size() + self.epa * ENTRY + (addr % ipa) * self.data
    }
    fn header(&self) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        for (i, v) in [
            self.ipe,
            self.epa,
            self.hdr,
            self.data,
            self.area_size(),
            self.total,
            self.areas,
        ]
        .into_iter()
        .enumerate()
        {
            b[i * 4..i * 4 + 4].copy_from_slice(&(v as u32).to_le_bytes());
        }
        b
    }
}

const FDC: Layout = Layout {
    ipe: 16,
    epa: 1,
    hdr: 0x10000,
    data: 0x2000,
    areas: 8,
    total: 128,
    magic: 0x10c0_0005,
};
const PB2: Layout = Layout {
    ipe: 16,
    epa: 1,
    hdr: 0x10000,
    data: 0x10000,
    areas: 2,
    total: 32,
    magic: 0x10c0_0006,
};
/// 512 sub-blocks of 64 KiB per area makes the file ~8.6 GiB, so items in
/// high areas sit beyond 4 GiB (exercising 64-bit offset arithmetic).
/// Present but disabled on VMFS6 (pointer blocks live in .sbc.sf).
const PBC: Layout = Layout {
    ipe: 16,
    epa: 1,
    hdr: 0x10000,
    data: 0x10000,
    areas: 0,
    total: 0,
    magic: 0x10c0_0004,
};
const SBC: Layout = Layout {
    ipe: 512,
    epa: 1,
    hdr: 0x10000,
    data: 0x10000,
    areas: 256,
    total: 512 * 256,
    magic: 0x10c0_0003,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Res {
    Fdc,
    Sbc,
    Pb2,
    Fbb,
    Pbc,
}

/// Inode contents for [`Image::write_inode`].
#[derive(Clone, Default)]
pub struct InodeSpec {
    pub ftype: u32,
    pub size: u64,
    pub blk_size: u64,
    pub zla: u32,
    pub blocks: Vec<BlockId>,
    pub inline: Vec<u8>,
    pub mode: u32,
    pub mtime: u32,
}

pub struct DirEnt {
    pub name: String,
    pub ftype: u32,
    pub id: BlockId,
}

pub struct Image {
    pub paths: Vec<PathBuf>,
    files: Vec<File>,
    part: Partition,
    part_offset: u64,
    /// (first, last) segment of each extent.
    extents: Vec<(u64, u64)>,
    next_fb: u64,
    fb_used: u64,
    next_fd: u64,
    next_sb: u64,
    next_pb2: u64,
    res_blocks: HashMap<u8, Vec<u64>>,
    sbc_map: HashMap<u64, u64>,
    pb2_arrays: HashMap<u64, Vec<u64>>,
    fbb: Layout,
    total_segments: u64,
}

pub fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

impl Image {
    /// Create extent files in `dir`. `segments` lists the number of 256 MiB
    /// segments in each extent.
    pub fn new(dir: &Path, part: Partition, segments: &[u64]) -> Image {
        let part_offset = if part == Partition::Raw {
            0
        } else {
            2048 * 512
        };
        let mut extents = Vec::new();
        let mut paths = Vec::new();
        let mut files = Vec::new();
        let mut first = 0;
        for (i, &n) in segments.iter().enumerate() {
            extents.push((first, first + n - 1));
            first += n;
            let p = dir.join(format!("extent{i}.img"));
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            f.set_len(part_offset + VOL_OFF + DATA_OFF + n * SEG)
                .unwrap();
            paths.push(p);
            files.push(f);
        }
        let total_segments = first;
        let total_blocks = total_segments * SEG / BS;
        let fbb = Layout {
            ipe: 1024,
            epa: 4,
            hdr: 0x10000,
            data: 0,
            areas: total_blocks.div_ceil(4096),
            total: total_blocks,
            magic: 0x10c0_0002,
        };
        let mut img = Image {
            paths,
            files,
            part,
            part_offset,
            extents,
            next_fb: 7,
            fb_used: 0,
            next_fd: 0,
            next_sb: 0,
            next_pb2: 0,
            res_blocks: HashMap::new(),
            sbc_map: HashMap::new(),
            pb2_arrays: HashMap::new(),
            fbb,
            total_segments,
        };
        // FDC must start at block 7 (first block after the heartbeats).
        for (r, l) in [
            (Res::Fdc, FDC),
            (Res::Pb2, PB2),
            (Res::Fbb, fbb),
            (Res::Pbc, PBC),
        ] {
            let n = l.size().div_ceil(BS);
            let blocks = (0..n).map(|_| img.alloc_fb()).collect();
            img.res_blocks.insert(r as u8, blocks);
        }
        img
    }

    pub fn alloc_fb(&mut self) -> u64 {
        let b = self.next_fb;
        self.next_fb += 1;
        self.fb_used += 1;
        b
    }

    /// Reserve 512 contiguous, 512-aligned blocks for a large file block.
    pub fn alloc_lfb(&mut self, at_block: u64) -> u64 {
        assert!(at_block >= self.next_fb && at_block.is_multiple_of(512));
        self.fb_used += 512;
        at_block
    }

    pub fn alloc_fd(&mut self) -> BlockId {
        let n = self.next_fd;
        self.next_fd += 1;
        BlockId::descriptor(n / FDC.ipe, n % FDC.ipe)
    }

    /// An inode in FDC area 7, beyond the bootstrap block.
    pub fn alloc_fd_far(&mut self) -> BlockId {
        BlockId::descriptor(7, 3)
    }

    pub fn alloc_sb(&mut self) -> BlockId {
        let n = self.next_sb;
        self.next_sb += 1;
        BlockId::sub(n / SBC.ipe, n % SBC.ipe)
    }

    /// A sub-block stored more than 4 GiB into `.sbc.sf`.
    pub fn alloc_sb_far(&mut self, item: u64) -> BlockId {
        let b = BlockId::sub(200, item);
        assert!(SBC.item_pos(200, item) > 1 << 32);
        b
    }

    pub fn alloc_pb2(&mut self) -> BlockId {
        let n = self.next_pb2;
        self.next_pb2 += 1;
        BlockId::pointer2(n / PB2.ipe, n % PB2.ipe)
    }

    pub fn dev_write(&self, mut pos: u64, mut data: &[u8]) {
        while !data.is_empty() {
            let seg = pos / SEG;
            let (i, &(first, last)) = self
                .extents
                .iter()
                .enumerate()
                .find(|(_, (f, l))| seg >= *f && seg <= *l)
                .expect("pos beyond volume");
            let local = pos - first * SEG;
            let n = ((last + 1) * SEG - pos).min(data.len() as u64) as usize;
            self.files[i]
                .write_all_at(&data[..n], self.part_offset + VOL_OFF + DATA_OFF + local)
                .unwrap();
            pos += n as u64;
            data = &data[n..];
        }
    }

    pub fn write_fb(&self, fb: u64, off: u64, data: &[u8]) {
        assert!(off + data.len() as u64 <= BS);
        self.dev_write(fb * BS + off, data);
    }

    fn res_write(&mut self, r: Res, mut off: u64, mut data: &[u8]) {
        while !data.is_empty() {
            let idx = off / BS;
            let n = (BS - off % BS).min(data.len() as u64) as usize;
            let fb = if r == Res::Sbc {
                if let Some(&fb) = self.sbc_map.get(&idx) {
                    fb
                } else {
                    let fb = self.alloc_fb();
                    self.sbc_map.insert(idx, fb);
                    let per = PB2.data / 8;
                    let arr = self
                        .pb2_arrays
                        .entry(idx / per)
                        .or_insert_with(|| vec![0; per as usize]);
                    arr[(idx % per) as usize] = BlockId::file(fb).0;
                    fb
                }
            } else {
                self.res_blocks[&(r as u8)][idx as usize]
            };
            self.write_fb(fb, off % BS, &data[..n]);
            off += n as u64;
            data = &data[n..];
        }
    }

    pub fn write_sb(&mut self, sb: BlockId, off: u64, data: &[u8]) {
        assert!(off + data.len() as u64 <= SBS);
        let pos = SBC.item_pos(sb.sb_entry(), sb.sb_item());
        self.res_write(Res::Sbc, pos + off, data);
    }

    /// Store a pointer block (array of block ids) in `.sbc.sf`.
    pub fn write_pb(&mut self, pb: BlockId, ptrs: &[(usize, BlockId)]) {
        let mut buf = vec![0u8; SBS as usize];
        for &(i, b) in ptrs {
            buf[i * 8..i * 8 + 8].copy_from_slice(&b.0.to_le_bytes());
        }
        self.write_sb(pb, 0, &buf);
    }

    pub fn write_pb2(&mut self, pb: BlockId, ptrs: &[(usize, BlockId)]) {
        let mut buf = vec![0u8; PB2.data as usize];
        for &(i, b) in ptrs {
            buf[i * 8..i * 8 + 8].copy_from_slice(&b.0.to_le_bytes());
        }
        let pos = PB2.item_pos(pb.pb2_entry(), pb.pb2_item());
        self.res_write(Res::Pb2, pos, &buf);
    }

    pub fn write_inode(&mut self, id: BlockId, s: &InodeSpec) {
        let mut b = vec![0u8; 0x2000];
        let p32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let p64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        p32(&mut b, 0, 0x10c0_0001);
        p32(&mut b, 0x1000, id.0 as u32);
        p32(&mut b, 0x1004, 1);
        p32(&mut b, 0x1008, 1);
        p32(&mut b, 0x100c, s.ftype);
        p64(&mut b, 0x1014, s.size);
        p64(&mut b, 0x101c, s.blk_size);
        p64(
            &mut b,
            0x1024,
            s.blocks.iter().filter(|b| b.0 != 0).count() as u64,
        );
        p32(&mut b, 0x102c, s.mtime);
        p32(&mut b, 0x1030, s.mtime);
        p32(&mut b, 0x1034, s.mtime);
        p32(&mut b, 0x1040, if s.mode == 0 { 0o644 } else { s.mode });
        p32(&mut b, 0x1044, s.zla);
        if s.inline.is_empty() {
            for (i, blk) in s.blocks.iter().enumerate() {
                p64(&mut b, 0x1600 + i * 8, blk.0);
            }
        } else {
            b[0x1200..0x1200 + s.inline.len()].copy_from_slice(&s.inline);
        }
        let pos = FDC.item_pos(id.fd_entry(), id.fd_item());
        self.res_write(Res::Fdc, pos, &b);
    }

    pub fn inline_file(&mut self, id: BlockId, ftype: u32, data: &[u8]) {
        self.write_inode(
            id,
            &InodeSpec {
                ftype,
                size: data.len() as u64,
                blk_size: BS,
                zla: 4301 + 4,
                inline: data.to_vec(),
                ..Default::default()
            },
        );
    }

    /// Directory content for the given entries ("." and ".." first).
    pub fn dir_bytes(entries: &[DirEnt], empty_slot_after: Option<usize>) -> Vec<u8> {
        let mut rest: Vec<Option<&DirEnt>> = entries[2..].iter().map(Some).collect();
        if let Some(i) = empty_slot_after {
            rest.insert(i, None);
        }
        let pages = rest.len().div_ceil(14).max(1);
        let size = 0x11000 + pages * 0x1000;
        let mut b = vec![0u8; size];
        let put = |b: &mut [u8], off: usize, e: &DirEnt| {
            b[off..off + 4].copy_from_slice(&e.ftype.to_le_bytes());
            b[off + 4..off + 8].copy_from_slice(&(e.id.0 as u32).to_le_bytes());
            b[off + 8..off + 12].copy_from_slice(&1u32.to_le_bytes());
            b[off + 24..off + 24 + e.name.len()].copy_from_slice(e.name.as_bytes());
        };
        put(&mut b, 0x3b8, &entries[0]);
        put(&mut b, 0x3b8 + 0x120, &entries[1]);
        for (i, e) in rest.iter().enumerate() {
            if let Some(e) = e {
                put(
                    &mut b,
                    0x11000 + (i / 14) * 0x1000 + 0x40 + (i % 14) * 0x120,
                    e,
                );
            }
        }
        let nib = |b: &mut [u8], p: usize, v: u8| {
            let byte = &mut b[0x10040 + p / 2];
            if p.is_multiple_of(2) {
                *byte |= v << 4
            } else {
                *byte |= v
            }
        };
        for p in 1..=pages {
            nib(&mut b, p, 1);
        }
        nib(&mut b, pages + 1, 8);
        b
    }

    /// Write a directory using file blocks.
    pub fn fb_dir(&mut self, id: BlockId, entries: &[DirEnt], empty_slot_after: Option<usize>) {
        let data = Self::dir_bytes(entries, empty_slot_after);
        let fb = self.alloc_fb();
        self.write_fb(fb, 0, &data);
        self.write_inode(
            id,
            &InodeSpec {
                ftype: 2,
                size: data.len() as u64,
                blk_size: BS,
                zla: 1,
                blocks: vec![BlockId::file(fb)],
                mode: 0o755,
                ..Default::default()
            },
        );
    }

    /// Write a directory using sub-blocks.
    pub fn sb_dir(&mut self, id: BlockId, entries: &[DirEnt]) {
        let data = Self::dir_bytes(entries, None);
        let mut blocks = Vec::new();
        for chunk in data.chunks(SBS as usize) {
            let sb = self.alloc_sb();
            self.write_sb(sb, 0, chunk);
            blocks.push(sb);
        }
        self.write_inode(
            id,
            &InodeSpec {
                ftype: 2,
                size: data.len() as u64,
                blk_size: SBS,
                zla: 2,
                blocks,
                mode: 0o755,
                ..Default::default()
            },
        );
    }

    /// Write resource file inodes, bitmaps, headers and partition tables.
    /// Returns directory entries for the resource files.
    pub fn resource_dirents(ids: [BlockId; 5]) -> Vec<DirEnt> {
        let [fdc_id, sbc_id, pb2_id, fbb_id, pbc_id] = ids;
        vec![
            DirEnt {
                name: ".pbc.sf".into(),
                ftype: 5,
                id: pbc_id,
            },
            DirEnt {
                name: ".fdc.sf".into(),
                ftype: 5,
                id: fdc_id,
            },
            DirEnt {
                name: ".sbc.sf".into(),
                ftype: 5,
                id: sbc_id,
            },
            DirEnt {
                name: ".pb2.sf".into(),
                ftype: 5,
                id: pb2_id,
            },
            DirEnt {
                name: ".fbb.sf".into(),
                ftype: 5,
                id: fbb_id,
            },
        ]
    }

    pub fn finish_resources(&mut self, ids: [BlockId; 5]) {
        let [fdc_id, sbc_id, pb2_id, fbb_id, pbc_id] = ids;
        let res_inode = |blocks: &[u64], size: u64| InodeSpec {
            ftype: 5,
            size,
            blk_size: BS,
            zla: 1,
            blocks: blocks.iter().map(|&b| BlockId::file(b)).collect(),
            ..Default::default()
        };
        let fdc_blocks = self.res_blocks[&(Res::Fdc as u8)].clone();
        self.write_inode(fdc_id, &res_inode(&fdc_blocks, FDC.size()));
        let pb2_blocks = self.res_blocks[&(Res::Pb2 as u8)].clone();
        self.write_inode(pb2_id, &res_inode(&pb2_blocks, PB2.size()));
        let fbb_blocks = self.res_blocks[&(Res::Fbb as u8)].clone();
        let fbb = self.fbb;
        self.write_inode(fbb_id, &res_inode(&fbb_blocks, fbb.size()));
        let pbc_blocks = self.res_blocks[&(Res::Pbc as u8)].clone();
        self.write_inode(pbc_id, &res_inode(&pbc_blocks, PBC.size()));

        // .sbc.sf is addressed through .pb2.sf pointer blocks. Touch its
        // header first so the mapping is complete before writing pointers.
        self.res_write(Res::Sbc, 0, &SBC.header());
        let per = PB2.data / 8;
        let n_pb2 = SBC.size().div_ceil(BS).div_ceil(per);
        let mut sbc_blocks = Vec::new();
        for k in 0..n_pb2 {
            let pb = BlockId::pointer2(0, 16 - n_pb2 + k);
            let arr = self
                .pb2_arrays
                .get(&k)
                .cloned()
                .unwrap_or_else(|| vec![0; per as usize]);
            let ptrs: Vec<(usize, BlockId)> = arr
                .iter()
                .enumerate()
                .filter(|(_, v)| **v != 0)
                .map(|(i, v)| (i, BlockId(*v)))
                .collect();
            self.write_pb2(pb, &ptrs);
            sbc_blocks.push(pb);
        }
        self.write_inode(
            sbc_id,
            &InodeSpec {
                ftype: 5,
                size: SBC.size(),
                blk_size: BS,
                zla: 5,
                blocks: sbc_blocks,
                ..Default::default()
            },
        );

        // Headers and bitmap entries.
        for (r, l) in [
            (Res::Fdc, FDC),
            (Res::Pb2, PB2),
            (Res::Fbb, fbb),
            (Res::Pbc, PBC),
        ] {
            self.res_write(r, 0, &l.header());
        }
        let mut left_used = self.fb_used;
        for (r, l) in [(Res::Fdc, FDC), (Res::Fbb, fbb)] {
            let mut id = 0u32;
            for area in 0..l.areas {
                for e in 0..l.epa {
                    let mut b = vec![0u8; 0x1010];
                    b[0..4].copy_from_slice(&l.magic.to_le_bytes());
                    let (total, free) = if r == Res::Fdc {
                        let used = self
                            .next_fd
                            .saturating_sub(u64::from(id) * l.ipe)
                            .min(l.ipe);
                        (l.ipe, l.ipe - used)
                    } else {
                        let total = l.ipe.min(l.total.saturating_sub(u64::from(id) * l.ipe));
                        let used = left_used.min(total);
                        left_used -= used;
                        (total, total - used)
                    };
                    b[0x1000..0x1004].copy_from_slice(&id.to_le_bytes());
                    b[0x1004..0x1008].copy_from_slice(&(total as u32).to_le_bytes());
                    b[0x1008..0x100c].copy_from_slice(&(free as u32).to_le_bytes());
                    self.res_write(r, l.hdr + area * l.area_size() + e * ENTRY, &b);
                    id += 1;
                }
            }
        }
        self.write_headers();
    }

    pub fn fb_used(&self) -> u64 {
        self.fb_used
    }

    pub fn total_blocks(&self) -> u64 {
        self.fbb.total
    }

    fn write_headers(&self) {
        let mut fsi = vec![0u8; 512];
        fsi[0..4].copy_from_slice(&0x2fab_f15eu32.to_le_bytes());
        fsi[4..8].copy_from_slice(&24u32.to_le_bytes());
        fsi[8] = 6;
        fsi[9..25].copy_from_slice(&FS_UUID);
        fsi[29..35].copy_from_slice(b"testds");
        fsi[157..161].copy_from_slice(&512u32.to_le_bytes());
        fsi[161..169].copy_from_slice(&BS.to_le_bytes());
        fsi[169..173].copy_from_slice(&1_700_000_000u32.to_le_bytes());
        fsi[177..193].copy_from_slice(&LVM_UUID);
        fsi[217..221].copy_from_slice(&(SBS as u32).to_le_bytes());
        self.dev_write(0x20_0000, &fsi);

        let n_ext = self.extents.len() as u32;
        for (i, &(first, last)) in self.extents.iter().enumerate() {
            let mut v = vec![0u8; 0x2000];
            v[0..4].copy_from_slice(&0xc001_d00du32.to_le_bytes());
            v[4..8].copy_from_slice(&6u32.to_le_bytes());
            v[14] = i as u8;
            v[18..26].copy_from_slice(b"testvol\0");
            v[130..146].copy_from_slice(&[i as u8; 16]);
            let l = 0x1000;
            v[l..l + 8].copy_from_slice(&(self.total_segments * SEG).to_le_bytes());
            v[l + 8..l + 16]
                .copy_from_slice(&(self.total_segments + u64::from(n_ext)).to_le_bytes());
            v[l + 0x54..l + 0x64].copy_from_slice(&LVM_UUID);
            v[l + 0x74..l + 0x78].copy_from_slice(&((last - first + 1) as u32).to_le_bytes());
            v[l + 0x78..l + 0x7c].copy_from_slice(&(first as u32).to_le_bytes());
            v[l + 0x80..l + 0x84].copy_from_slice(&(last as u32).to_le_bytes());
            v[l + 0x90..l + 0x94].copy_from_slice(&n_ext.to_le_bytes());
            let f = &self.files[i];
            f.write_all_at(&v, self.part_offset + VOL_OFF).unwrap();
            self.write_partition_table(f, (last - first + 1) * SEG);
        }
    }

    fn write_partition_table(&self, f: &File, ext_size: u64) {
        let start_lba = self.part_offset / 512;
        let sectors = (VOL_OFF + DATA_OFF + ext_size) / 512;
        let mut mbr = vec![0u8; 512];
        mbr[510] = 0x55;
        mbr[511] = 0xaa;
        match self.part {
            Partition::Raw => return,
            Partition::Mbr => {
                mbr[446 + 4] = 0xfb;
                mbr[446 + 8..446 + 12].copy_from_slice(&(start_lba as u32).to_le_bytes());
                mbr[446 + 12..446 + 16].copy_from_slice(&(sectors as u32).to_le_bytes());
            }
            Partition::Gpt => {
                mbr[446 + 4] = 0xee;
                mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
                mbr[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
                let mut hdr = vec![0u8; 512];
                hdr[0..8].copy_from_slice(b"EFI PART");
                hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
                hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
                hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
                hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
                hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
                f.write_all_at(&hdr, 512).unwrap();
                let mut ents = vec![0u8; 128 * 128];
                // A non-VMFS partition first (EFI system partition GUID).
                ents[0..16].copy_from_slice(&[
                    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9,
                    0x3e, 0xc9, 0x3b,
                ]);
                ents[32..40].copy_from_slice(&64u64.to_le_bytes());
                ents[40..48].copy_from_slice(&1000u64.to_le_bytes());
                let e = 128;
                ents[e..e + 16].copy_from_slice(&[
                    0x2a, 0xe0, 0x31, 0xaa, 0x0f, 0x40, 0xdb, 0x11, 0x95, 0x90, 0x00, 0x0c, 0x29,
                    0x11, 0xd1, 0xb8,
                ]);
                ents[e + 32..e + 40].copy_from_slice(&start_lba.to_le_bytes());
                ents[e + 40..e + 48].copy_from_slice(&(start_lba + sectors - 1).to_le_bytes());
                f.write_all_at(&ents, 1024).unwrap();
            }
        }
        f.write_all_at(&mbr, 0).unwrap();
    }
}

/// Expected contents of a file: everything not listed is zero.
#[derive(Clone, Debug)]
pub struct Expect {
    pub size: u64,
    pub chunks: Vec<(u64, Vec<u8>)>,
}

impl Expect {
    pub fn bytes(&self, off: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let end = off + len as u64;
        for (o, d) in &self.chunks {
            let (cs, ce) = (*o, *o + d.len() as u64);
            let (s, e) = (cs.max(off), ce.min(end));
            if s < e {
                out[(s - off) as usize..(e - off) as usize]
                    .copy_from_slice(&d[(s - cs) as usize..(e - cs) as usize]);
            }
        }
        out
    }
}

pub struct Standard {
    pub image: Image,
    pub files: HashMap<&'static str, Expect>,
}

/// The .vmx of the fixture's /vm1 VM.
pub const VM1_VMX: &str = r#".encoding = "UTF-8"
displayName = "vm one"
memSize = "4096"
numvcpus = "2"
firmware = "efi"
guestOS = "debian12-64"
scsi0.present = "TRUE"
scsi0.virtualDev = "pvscsi"
scsi0:0.present = "TRUE"
scsi0:0.fileName = "/vmfs/volumes/testds/vm1/vm1.vmdk"
sata0.present = "TRUE"
sata0:0.present = "TRUE"
sata0:0.deviceType = "cdrom-image"
sata0:0.fileName = "/vmfs/volumes/iso/debian.iso"
ethernet0.present = "TRUE"
ethernet0.virtualDev = "vmxnet3"
ethernet0.addressType = "generated"
ethernet0.generatedAddress = "00:0c:29:01:02:03"
"#;

pub const THIN_SIZE: u64 = 3 << 40; // 3 TiB
pub const PB_SINGLE_SIZE: u64 = 9 << 30;

/// Build an image containing every addressing mode the reader supports.
pub fn standard(dir: &Path, part: Partition, segments: &[u64]) -> Standard {
    let mut img = Image::new(dir, part, segments);
    let mut files: HashMap<&'static str, Expect> = HashMap::new();
    let root = img.alloc_fd();
    assert_eq!(root.0, 4);
    let res_ids = [
        img.alloc_fd(),
        img.alloc_fd(),
        img.alloc_fd(),
        img.alloc_fd(),
        img.alloc_fd(),
    ];
    let fd = |img: &mut Image| img.alloc_fd();
    let mut root_ents = vec![
        DirEnt {
            name: ".".into(),
            ftype: 2,
            id: root,
        },
        DirEnt {
            name: "..".into(),
            ftype: 2,
            id: root,
        },
    ];
    let mut vm_ents = Vec::new();

    // Inline file.
    let id = fd(&mut img);
    let data = b"hello from an inline VMFS6 file\n".to_vec();
    img.inline_file(id, 3, &data);
    root_ents.push(DirEnt {
        name: "inline.txt".into(),
        ftype: 3,
        id,
    });
    files.insert(
        "/inline.txt",
        Expect {
            size: data.len() as u64,
            chunks: vec![(0, data)],
        },
    );

    // Inode beyond the FDC bootstrap block.
    let id = img.alloc_fd_far();
    let data = b"far inode\n".to_vec();
    img.inline_file(id, 3, &data);
    root_ents.push(DirEnt {
        name: "far-inode.txt".into(),
        ftype: 3,
        id,
    });
    files.insert(
        "/far-inode.txt",
        Expect {
            size: data.len() as u64,
            chunks: vec![(0, data)],
        },
    );

    // Sub-block file: data, hole, data in a sub-block beyond 4 GiB of .sbc.sf.
    let id = fd(&mut img);
    let (a, far) = (img.alloc_sb(), img.alloc_sb_far(5));
    let d0 = pattern(1, SBS as usize);
    let d2 = pattern(2, 150_000 - 2 * SBS as usize);
    img.write_sb(a, 0, &d0);
    img.write_sb(far, 0, &d2);
    img.write_inode(
        id,
        &InodeSpec {
            ftype: 3,
            size: 150_000,
            blk_size: SBS,
            zla: 2,
            blocks: vec![a, BlockId(0), far],
            ..Default::default()
        },
    );
    root_ents.push(DirEnt {
        name: "small-sb.bin".into(),
        ftype: 3,
        id,
    });
    files.insert(
        "/small-sb.bin",
        Expect {
            size: 150_000,
            chunks: vec![(0, d0), (2 * SBS, d2)],
        },
    );

    // A file whose only sub-block is beyond 4 GiB of .sbc.sf (no holes).
    let id = fd(&mut img);
    let far2 = img.alloc_sb_far(9);
    let d = pattern(6, 1000);
    img.write_sb(far2, 0, &d);
    img.write_inode(
        id,
        &InodeSpec {
            ftype: 3,
            size: 1000,
            blk_size: SBS,
            zla: 2,
            blocks: vec![far2],
            ..Default::default()
        },
    );
    root_ents.push(DirEnt {
        name: "far-sb.bin".into(),
        ftype: 3,
        id,
    });
    files.insert(
        "/far-sb.bin",
        Expect {
            size: 1000,
            chunks: vec![(0, d)],
        },
    );

    // Direct file blocks with a hole and a to-be-zeroed block holding junk.
    let id = fd(&mut img);
    let size = 5 * BS + 123;
    let (b0, b2, b3, b4) = (
        img.alloc_fb(),
        img.alloc_fb(),
        img.alloc_fb(),
        img.alloc_fb(),
    );
    let d0 = pattern(3, BS as usize);
    let d3 = pattern(4, BS as usize);
    let d4 = pattern(5, 123);
    img.write_fb(b0, 0, &d0);
    img.write_fb(b2, 0, &pattern(99, BS as usize)); // junk under TBZ
    img.write_fb(b3, 0, &d3);
    img.write_fb(b4, 0, &d4);
    let blocks = vec![
        BlockId::file(b0),
        BlockId(0),
        BlockId::file(b2).with_tbz(),
        BlockId::file(b3),
        BlockId::file(b4),
    ];
    img.write_inode(
        id,
        &InodeSpec {
            ftype: 3,
            size,
            blk_size: BS,
            zla: 1,
            blocks,
            ..Default::default()
        },
    );
    root_ents.push(DirEnt {
        name: "fb-direct.bin".into(),
        ftype: 3,
        id,
    });
    files.insert(
        "/fb-direct.bin",
        Expect {
            size,
            chunks: vec![(0, d0), (3 * BS, d3), (4 * BS, d4)],
        },
    );

    // Single-indirect pointer blocks, 9 GiB, two pointer blocks.
    let id = fd(&mut img);
    let (pb0, pb1) = (img.alloc_sb(), img.alloc_sb());
    let mut ptrs0 = Vec::new();
    let mut chunks = Vec::new();
    for (i, seed) in [(0usize, 10u64), (7, 11), (8191, 12)] {
        let b = img.alloc_fb();
        let d = pattern(seed, BS as usize);
        img.write_fb(b, 0, &d);
        ptrs0.push((i, BlockId::file(b)));
        chunks.push((i as u64 * BS, d));
    }
    img.write_pb(pb0, &ptrs0);
    let b = img.alloc_fb();
    let d = pattern(13, BS as usize);
    img.write_fb(b, 0, &d);
    img.write_pb(pb1, &[(5, BlockId::file(b))]);
    chunks.push(((8192 + 5) * BS, d));
    img.write_inode(
        id,
        &InodeSpec {
            ftype: 3,
            size: PB_SINGLE_SIZE,
            blk_size: BS,
            zla: 3,
            blocks: vec![
                BlockId::pointer(pb0.sb_entry(), pb0.sb_item()),
                BlockId::pointer(pb1.sb_entry(), pb1.sb_item()),
            ],
            ..Default::default()
        },
    );
    root_ents.push(DirEnt {
        name: "pb-single.bin".into(),
        ftype: 3,
        id,
    });
    files.insert(
        "/pb-single.bin",
        Expect {
            size: PB_SINGLE_SIZE,
            chunks,
        },
    );

    // PB2-addressed file.
    let id = fd(&mut img);
    let pb = img.alloc_pb2();
    let size = 3 * BS + BS / 2;
    let (x0, x2, x3) = (img.alloc_fb(), img.alloc_fb(), img.alloc_fb());
    let (d0, d2, d3) = (
        pattern(20, BS as usize),
        pattern(21, BS as usize),
        pattern(22, (BS / 2) as usize),
    );
    img.write_fb(x0, 0, &d0);
    img.write_fb(x2, 0, &d2);
    img.write_fb(x3, 0, &d3);
    img.write_pb2(
        pb,
        &[
            (0, BlockId::file(x0)),
            (2, BlockId::file(x2)),
            (3, BlockId::file(x3)),
        ],
    );
    img.write_inode(
        id,
        &InodeSpec {
            ftype: 3,
            size,
            blk_size: BS,
            zla: 5,
            blocks: vec![pb],
            ..Default::default()
        },
    );
    root_ents.push(DirEnt {
        name: "pb2-file.bin".into(),
        ftype: 3,
        id,
    });
    files.insert(
        "/pb2-file.bin",
        Expect {
            size,
            chunks: vec![(0, d0), (2 * BS, d2), (3 * BS, d3)],
        },
    );

    // 3 TiB thin disk using double-indirect pointer blocks.
    let flat_id = fd(&mut img);
    let primary = img.alloc_sb();
    let mut sec_ptrs = Vec::new();
    let mut chunks = Vec::new();
    for (blk_index, seed) in [
        (0u64, 30u64),
        (1, 31),
        (2_621_440, 32),
        (THIN_SIZE / BS - 1, 33),
    ] {
        let (sec, sub) = ((blk_index / 8192) as usize, (blk_index % 8192) as usize);
        let s = match sec_ptrs.iter().find(|(i, _)| *i == sec) {
            Some(&(_, s)) => s,
            None => {
                let s = img.alloc_sb();
                sec_ptrs.push((sec, s));
                s
            }
        };
        let b = img.alloc_fb();
        let d = pattern(seed, BS as usize);
        img.write_fb(b, 0, &d);
        chunks.push((blk_index * BS, d));
        img.write_sb(s, (sub * 8) as u64, &BlockId::file(b).0.to_le_bytes());
    }
    img.write_pb(
        primary,
        &sec_ptrs
            .iter()
            .map(|&(i, s)| (i, BlockId::pointer(s.sb_entry(), s.sb_item())))
            .collect::<Vec<_>>(),
    );
    img.write_inode(
        flat_id,
        &InodeSpec {
            ftype: 3,
            size: THIN_SIZE,
            blk_size: BS,
            zla: 4301 + 3,
            blocks: vec![BlockId::pointer(primary.sb_entry(), primary.sb_item())],
            ..Default::default()
        },
    );
    vm_ents.push(DirEnt {
        name: "vm1-flat.vmdk".into(),
        ftype: 3,
        id: flat_id,
    });
    files.insert(
        "/vm1/vm1-flat.vmdk",
        Expect {
            size: THIN_SIZE,
            chunks,
        },
    );

    let desc_id = fd(&mut img);
    let desc = format!(
        "# Disk DescriptorFile\nversion=1\nencoding=\"UTF-8\"\nCID=fffffffe\nparentCID=ffffffff\ncreateType=\"vmfs\"\n\n# Extent description\nRW {} VMFS \"vm1-flat.vmdk\"\n\nddb.adapterType = \"lsilogic\"\n",
        THIN_SIZE / 512
    );
    img.inline_file(desc_id, 3, desc.as_bytes());
    vm_ents.push(DirEnt {
        name: "vm1.vmdk".into(),
        ftype: 3,
        id: desc_id,
    });

    // The VM's configuration: the disk by its ESXi path on this datastore
    // ("testds"), plus a CD-ROM that conversion must skip.
    let vmx_id = fd(&mut img);
    img.inline_file(vmx_id, 3, VM1_VMX.as_bytes());
    vm_ents.push(DirEnt {
        name: "vm1.vmx".into(),
        ftype: 3,
        id: vmx_id,
    });

    let snap_id = fd(&mut img);
    let snap = "# Disk DescriptorFile\ncreateType=\"seSparse\"\nparentFileNameHint=\"vm1.vmdk\"\nRW 6442450944 SESPARSE \"vm1-000001-sesparse.vmdk\"\n";
    img.inline_file(snap_id, 3, snap.as_bytes());
    vm_ents.push(DirEnt {
        name: "vm1-000001.vmdk".into(),
        ftype: 3,
        id: snap_id,
    });

    let up_id = fd(&mut img);
    img.inline_file(up_id, 4, b"../inline.txt");
    vm_ents.push(DirEnt {
        name: "up-link".into(),
        ftype: 4,
        id: up_id,
    });

    // Large file blocks (512 MiB each) placed at 1 GiB, i.e. on the second
    // extent when the volume is split.
    let id = fd(&mut img);
    let size = 600 * BS;
    let l0 = img.alloc_lfb(1024);
    let l1 = img.alloc_lfb(1536);
    let marks = [
        (0u64, 40u64),
        (300 * BS + 17, 41),
        (512 * BS, 42),
        (600 * BS - 4096, 43),
    ];
    let mut chunks = Vec::new();
    for (off, seed) in marks {
        let d = pattern(seed, 4096);
        let (lfb, within) = if off < 512 * BS {
            (l0, off)
        } else {
            (l1, off - 512 * BS)
        };
        img.dev_write(lfb * BS + within, &d);
        chunks.push((off, d));
    }
    img.write_inode(
        id,
        &InodeSpec {
            ftype: 3,
            size,
            blk_size: 512 * BS,
            zla: 1,
            blocks: vec![BlockId::large_file(l0), BlockId::large_file(l1)],
            ..Default::default()
        },
    );
    root_ents.push(DirEnt {
        name: "lfb.bin".into(),
        ftype: 3,
        id,
    });
    files.insert("/lfb.bin", Expect { size, chunks });

    // RDM.
    let id = fd(&mut img);
    img.write_inode(
        id,
        &InodeSpec {
            ftype: 6,
            size: 1 << 30,
            blk_size: BS,
            zla: 1,
            ..Default::default()
        },
    );
    root_ents.push(DirEnt {
        name: "rdm.vmdk".into(),
        ftype: 6,
        id,
    });

    // A directory with several pages and an empty slot.
    let many_id = fd(&mut img);
    let mut many = vec![
        DirEnt {
            name: ".".into(),
            ftype: 2,
            id: many_id,
        },
        DirEnt {
            name: "..".into(),
            ftype: 2,
            id: root,
        },
    ];
    for i in 0..40 {
        let id = fd(&mut img);
        let data = format!("file number {i}\n");
        img.inline_file(id, 3, data.as_bytes());
        many.push(DirEnt {
            name: format!("f{i:02}"),
            ftype: 3,
            id,
        });
    }
    img.fb_dir(many_id, &many, Some(5));
    root_ents.push(DirEnt {
        name: "many".into(),
        ftype: 2,
        id: many_id,
    });

    // vm1 directory (sub-block addressed) and a symlink to it.
    let vm_id = fd(&mut img);
    let mut vm_dir = vec![
        DirEnt {
            name: ".".into(),
            ftype: 2,
            id: vm_id,
        },
        DirEnt {
            name: "..".into(),
            ftype: 2,
            id: root,
        },
    ];
    vm_dir.extend(vm_ents);
    img.sb_dir(vm_id, &vm_dir);
    root_ents.push(DirEnt {
        name: "vm1".into(),
        ftype: 2,
        id: vm_id,
    });
    let link_id = fd(&mut img);
    img.inline_file(link_id, 4, b"vm1");
    root_ents.push(DirEnt {
        name: "link-vm1".into(),
        ftype: 4,
        id: link_id,
    });

    // A VM with one disk on another datastore, which cannot be converted.
    let two_vmx = fd(&mut img);
    let two_vmx_text = "displayName = \"two\"\nmemSize = \"1024\"\n\
        sata0.present = \"TRUE\"\nsata0:0.present = \"TRUE\"\nsata0:0.fileName = \"disk2.vmdk\"\n\
        scsi0.present = \"TRUE\"\nscsi0.virtualDev = \"lsilogic\"\n\
        scsi0:0.present = \"TRUE\"\nscsi0:0.fileName = \"padded.vmdk\"\n\
        scsi0:1.present = \"TRUE\"\nscsi0:1.fileName = \"/vmfs/volumes/elsewhere/two/x.vmdk\"\n";
    img.inline_file(two_vmx, 3, two_vmx_text.as_bytes());

    // VM folders whose descriptors do not name their flat file exactly.
    // Each folder: (name, [(descriptor, extent it names, NUL padding)],
    // [(flat file, seed)]).
    type Desc = (&'static str, &'static str, usize);
    type OddVm = (
        &'static str,
        &'static [Desc],
        &'static [(&'static str, u64)],
    );
    let odd_vms: [OddVm; 4] = [
        // Renamed VM: descriptor still names the old flat file.
        (
            "vm-renamed",
            &[("renamed.vmdk", "oldname-flat.vmdk", 0)],
            &[("renamed-flat.vmdk", 501)],
        ),
        // Two disks: one named in another letter case, one NUL-padded.
        (
            "vm-two",
            &[
                ("disk2.vmdk", "Data-Flat.vmdk", 0),
                ("padded.vmdk", "padded-flat.vmdk", 300),
            ],
            &[("data-flat.vmdk", 502), ("padded-flat.vmdk", 503)],
        ),
        // Descriptor and flat file with unrelated names; only the size matches.
        (
            "vm-orphan",
            &[("orphan.vmdk", "gone-flat.vmdk", 0)],
            &[("other-flat.vmdk", 504)],
        ),
        // A .vmdk that is not a readable descriptor (empty extent name means
        // garbage text), next to its flat file.
        (
            "vm-bad-desc",
            &[("bad.vmdk", "", 0)],
            &[("bad-flat.vmdk", 505)],
        ),
    ];
    for (dir_name, descs, flats) in odd_vms {
        let dir_id = fd(&mut img);
        let mut ents = vec![
            DirEnt {
                name: ".".into(),
                ftype: 2,
                id: dir_id,
            },
            DirEnt {
                name: "..".into(),
                ftype: 2,
                id: root,
            },
        ];
        for &(name, seed) in flats {
            let id = fd(&mut img);
            let fb = img.alloc_fb();
            let data = pattern(seed, BS as usize);
            img.write_fb(fb, 0, &data);
            img.write_inode(
                id,
                &InodeSpec {
                    ftype: 3,
                    size: BS,
                    blk_size: BS,
                    zla: 1,
                    blocks: vec![BlockId::file(fb)],
                    ..Default::default()
                },
            );
            ents.push(DirEnt {
                name: name.into(),
                ftype: 3,
                id,
            });
            let path: &'static str = Box::leak(format!("/{dir_name}/{name}").into_boxed_str());
            files.insert(
                path,
                Expect {
                    size: BS,
                    chunks: vec![(0, data)],
                },
            );
        }
        for &(name, extent, pad) in descs {
            let id = fd(&mut img);
            let mut text = if extent.is_empty() {
                b"this is not a disk descriptor\n".to_vec()
            } else {
                format!(
                    "# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\n\
                 createType=\"vmfs\"\n\n# Extent description\nRW {} VMFS \"{extent}\"\n",
                    BS / 512
                )
                .into_bytes()
            };
            text.resize(text.len() + pad, 0);
            img.inline_file(id, 3, &text);
            ents.push(DirEnt {
                name: name.into(),
                ftype: 3,
                id,
            });
        }
        if dir_name == "vm-two" {
            ents.push(DirEnt {
                name: "two.vmx".into(),
                ftype: 3,
                id: two_vmx,
            });
        }
        img.fb_dir(dir_id, &ents, None);
        root_ents.push(DirEnt {
            name: dir_name.into(),
            ftype: 2,
            id: dir_id,
        });
    }

    root_ents.extend(Image::resource_dirents(res_ids));
    img.fb_dir(root, &root_ents, None);
    img.finish_resources(res_ids);
    // Root and resource inodes must be readable through the bootstrap FDC block.
    assert!(res_ids.iter().all(|i| i.fd_entry() == 0));
    Standard { image: img, files }
}
