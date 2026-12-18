//! Physical volumes ("extents") and the logical volume they form.
//!
//! A VMFS datastore lives on one or more extents. Each extent starts with a
//! volume header at `partition start + 1 MiB`; filesystem data for the
//! extent starts 16 MiB after that header. The logical volume is cut into
//! 256 MiB segments and every extent covers a contiguous segment range.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::bytes::{cstr, le16, le32, le64, uuid};
use crate::error::{Error, Result, corrupt};

pub const VOLINFO_MAGIC: u32 = 0xc001_d00d;
/// Volume header offset relative to the start of the partition.
pub const VOLINFO_OFFSET: u64 = 0x10_0000;
/// LVM header offset relative to the volume header.
const LVMINFO_OFFSET: usize = 0x1000;
/// Data area offset relative to the volume header.
pub const DATA_OFFSET: u64 = 0x100_0000;
pub const SEGMENT_SIZE: u64 = 256 * 1024 * 1024;

/// GPT partition type GUID for VMFS (AA31E02A-400F-11DB-9590-000C2911D1B8), on-disk byte order.
const GPT_VMFS_TYPE: [u8; 16] = [
    0x2a, 0xe0, 0x31, 0xaa, 0x0f, 0x40, 0xdb, 0x11, 0x95, 0x90, 0x00, 0x0c, 0x29, 0x11, 0xd1, 0xb8,
];
const MBR_TYPE_VMFS: u8 = 0xfb;
const MBR_TYPE_GPT_PROTECTIVE: u8 = 0xee;

#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub version: u32,
    pub name: String,
    pub uuid: [u8; 16],
    pub lun: u8,
    pub lvm_size: u64,
    pub lvm_blocks: u64,
    pub lvm_uuid: [u8; 16],
    pub num_segments: u32,
    pub first_segment: u32,
    pub last_segment: u32,
    pub num_extents: u32,
}

//Lets hope this makes sense, because I am not sure it does
impl VolumeInfo {
    fn parse(buf: &[u8]) -> Result<Self> {
        let magic = le32(buf, 0);
        if magic != VOLINFO_MAGIC {
            return Err(corrupt!("bad volume header magic {magic:#010x}"));
        }
        let l = LVMINFO_OFFSET;
        Ok(VolumeInfo {
            version: le32(buf, 4),
            lun: buf[14],
            name: cstr(&buf[18..46]),
            uuid: uuid(buf, 130),
            lvm_size: le64(buf, l),
            lvm_blocks: le64(buf, l + 0x08),
            lvm_uuid: uuid(buf, l + 0x54),
            num_segments: le32(buf, l + 0x74),
            first_segment: le32(buf, l + 0x78),
            last_segment: le32(buf, l + 0x80),
            num_extents: le32(buf, l + 0x90),
        })
    }
}

/// How the VMFS volume was located inside the file or device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionScheme {
    /// The file is the VMFS partition itself (e.g. `/dev/sdb1`).
    Raw,
    Mbr,
    Gpt,
}

/// One physical extent of a VMFS logical volume.
#[derive(Debug)]
pub struct Extent {
    pub path: PathBuf,
    file: File,
    /// Byte offset of the partition within `file`.
    pub partition_offset: u64,
    pub scheme: PartitionScheme,
    pub info: VolumeInfo,
}

fn read_exact_at(file: &File, buf: &mut [u8], pos: u64) -> std::io::Result<()> {
    file.read_exact_at(buf, pos)
}

/// Read up to `buf.len()` bytes, returning how many were read before EOF.
fn read_upto(file: &File, buf: &mut [u8], pos: u64) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], pos + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Candidate partition start offsets, in the order they should be tried.
fn partition_candidates(file: &File) -> Result<Vec<(u64, PartitionScheme)>> {
    let mut out = Vec::new();
    let mut mbr = [0u8; 512];
    if read_upto(file, &mut mbr, 0)? == 512 && le16(&mbr, 510) == 0xaa55 {
        let mut protective = false;
        for i in 0..4 {
            let e = 446 + i * 16;
            match mbr[e + 4] {
                MBR_TYPE_VMFS => {
                    out.push((u64::from(le32(&mbr, e + 8)) * 512, PartitionScheme::Mbr));
                }
                MBR_TYPE_GPT_PROTECTIVE => protective = true,
                _ => {}
            }
        }
        if protective {
            for sector in [512u64, 4096] {
                out.extend(gpt_vmfs_partitions(file, sector)?);
            }
        }
    }
    out.push((0, PartitionScheme::Raw));
    Ok(out)
}

fn gpt_vmfs_partitions(file: &File, sector: u64) -> Result<Vec<(u64, PartitionScheme)>> {
    let mut hdr = [0u8; 92];
    if read_upto(file, &mut hdr, sector)? != hdr.len() || &hdr[0..8] != b"EFI PART" {
        return Ok(Vec::new());
    }
    let entries_lba = le64(&hdr, 72);
    let count = le32(&hdr, 80).min(1024) as usize;
    let size = le32(&hdr, 84) as usize;
    if !(128..=4096).contains(&size) {
        return Ok(Vec::new());
    }
    let mut table = vec![0u8; count * size];
    let n = read_upto(file, &mut table, entries_lba.saturating_mul(sector))?;
    let mut out = Vec::new();
    for e in table[..n].chunks_exact(size) {
        if e[0..16] == GPT_VMFS_TYPE {
            out.push((le64(e, 32).saturating_mul(sector), PartitionScheme::Gpt));
        }
    }
    Ok(out)
}

impl Extent {
    /// Open a device, partition or disk image and locate its VMFS volume.
    ///
    /// Accepts a raw VMFS partition, or a whole disk with an MBR or GPT
    /// partition table containing a VMFS partition.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!("{}: {e}", path.display()),
            ))
        })?;
        let mut buf = vec![0u8; 0x2000];
        for (offset, scheme) in partition_candidates(&file)? {
            let Some(pos) = offset.checked_add(VOLINFO_OFFSET) else {
                continue;
            };
            if read_upto(&file, &mut buf, pos)? != buf.len() || le32(&buf, 0) != VOLINFO_MAGIC {
                continue;
            }
            let info = VolumeInfo::parse(&buf)?;
            if info.version != 6 {
                return Err(Error::Unsupported(format!(
                    "{}: VMFS volume version {} (only VMFS6 is supported)",
                    path.display(),
                    info.version
                )));
            }
            if info.last_segment < info.first_segment || info.num_segments == 0 {
                return Err(corrupt!(
                    "{}: invalid segment range in LVM header",
                    path.display()
                ));
            }
            return Ok(Extent {
                path: path.to_owned(),
                file,
                partition_offset: offset,
                scheme,
                info,
            });
        }
        Err(Error::Invalid(format!(
            "{}: no VMFS volume found",
            path.display()
        )))
    }

    fn data_base(&self) -> u64 {
        self.partition_offset + VOLINFO_OFFSET + DATA_OFFSET
    }

    /// Size of the logical-volume range this extent provides.
    pub fn size(&self) -> u64 {
        u64::from(self.info.num_segments) * SEGMENT_SIZE
    }

    pub fn start(&self) -> u64 {
        u64::from(self.info.first_segment) * SEGMENT_SIZE
    }

    fn read_at(&self, local: u64, buf: &mut [u8]) -> Result<()> {
        read_exact_at(&self.file, buf, self.data_base() + local).map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "{}: read of {} bytes at extent offset {:#x}: {e}",
                    self.path.display(),
                    buf.len(),
                    local
                ),
            ))
        })
    }
}

/// The logical volume formed by one or more extents.
#[derive(Debug)]
pub struct Lvm {
    pub extents: Vec<Extent>,
    pub uuid: [u8; 16],
    pub size: u64,
    pub num_extents: u32,
}

impl Lvm {
    pub fn open<P: AsRef<Path>>(paths: &[P], allow_missing_extents: bool) -> Result<Self> {
        if paths.is_empty() {
            return Err(Error::Invalid("no device given".into()));
        }
        let mut extents = Vec::new();
        for p in paths {
            let ext = Extent::open(p.as_ref())?;
            if let Some(first) = extents.first() {
                let first: &Extent = first;
                if first.info.lvm_uuid != ext.info.lvm_uuid {
                    return Err(Error::Invalid(format!(
                        "{} is not part of the same VMFS volume as {}",
                        ext.path.display(),
                        first.path.display()
                    )));
                }
                if first.info.lvm_size != ext.info.lvm_size
                    || first.info.num_extents != ext.info.num_extents
                {
                    return Err(corrupt!(
                        "LVM information mismatch for {}",
                        ext.path.display()
                    ));
                }
            }
            extents.push(ext);
        }
        extents.sort_by_key(|e| e.info.first_segment);
        for w in extents.windows(2) {
            if w[1].info.first_segment <= w[0].info.last_segment {
                return Err(Error::Invalid(format!(
                    "extents {} and {} overlap (same device given twice?)",
                    w[0].path.display(),
                    w[1].path.display()
                )));
            }
        }
        let first = &extents[0].info;
        let (uuid, size, num_extents) = (first.lvm_uuid, first.lvm_size, first.num_extents);
        if !allow_missing_extents && extents.len() as u32 != num_extents {
            return Err(Error::Invalid(format!(
                "volume has {num_extents} extent(s) but {} were given",
                extents.len()
            )));
        }
        Ok(Lvm {
            extents,
            uuid,
            size,
            num_extents,
        })
    }

    fn extent_for(&self, pos: u64) -> Option<&Extent> {
        let seg = pos / SEGMENT_SIZE;
        self.extents.iter().find(|e| {
            seg >= u64::from(e.info.first_segment) && seg <= u64::from(e.info.last_segment)
        })
    }

    /// Read from the logical volume. Reads may span several extents. But if an extent is missing, this will return an error rather than skipping over it.
    pub fn read_at(&self, mut pos: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let ext = self.extent_for(pos).ok_or_else(|| {
                Error::Invalid(format!(
                    "volume offset {pos:#x} is not on any extent that was given (missing extent?)"
                ))
            })?;
            let local = pos - ext.start();
            let avail = ext.size().saturating_sub(local);
            if avail == 0 {
                return Err(corrupt!(
                    "volume offset {pos:#x} is past the end of its extent"
                ));
            }
            let n = buf.len().min(usize::try_from(avail).unwrap_or(usize::MAX));
            let (head, tail) = buf.split_at_mut(n);
            ext.read_at(local, head)?;
            pos += n as u64;
            buf = tail;
        }
        Ok(())
    }
}
//scream into the void if you must, but this is a good place to scream into the void. I am screaming into the void right now, and it is a good place to scream into the void.
