//! Extract virtual disks (or any file) from a datastore to raw or qcow2.

use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::fs::{Filesystem, Run};
use crate::inode::{FileType, Inode};
use crate::qcow2::Qcow2Writer;
use crate::vmdk::{self, ExtentKind};

/// Read data in pieces of up to this size.
const CHUNK: usize = 4 << 20;
/// Granularity of zero detection for sparse raw output.
const SPARSE_GRAIN: usize = 64 << 10;

/// A piece of a virtual disk backed by a VMFS file.
#[derive(Debug, Clone)]
pub struct Segment {
    pub path: String,
    pub inode: Inode,
    /// Offset within the VMFS file where this segment's data starts.
    pub file_offset: u64,
    pub len: u64,
}

impl Segment {
    /// Bytes at the end of this segment that the VMFS file does not hold,
    /// because the descriptor claims more sectors than the flat file has.
    pub fn missing(&self) -> u64 {
        self.file_offset
            .saturating_add(self.len)
            .saturating_sub(self.inode.size)
            .min(self.len)
    }
}

/// A virtual disk: one or more segments laid end to end.
#[derive(Debug, Clone)]
pub struct DiskSource {
    pub segments: Vec<Segment>,
    pub size: u64,
    /// Set when the input was a descriptor that was followed.
    pub descriptor: Option<String>,
    /// How the input was resolved when it took a guess: a directory turned
    /// into its disk, or an extent the descriptor names that does not exist
    /// under that exact name. Show these to the user.
    pub notes: Vec<String>,
}

impl DiskSource {
    /// Segments whose flat file is shorter than the descriptor says.
    pub fn short_segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().filter(|s| s.missing() > 0)
    }

    /// Total bytes the descriptor claims that no flat file holds. Exporting
    /// with [`ExportOptions::allow_short_extents`] writes these as zeros.
    pub fn missing(&self) -> u64 {
        self.segments.iter().map(Segment::missing).sum()
    }

    /// Flat files holding data past the last byte any extent of the
    /// descriptor uses. That data is not part of the exported disk; it may
    /// mean the descriptor was truncated or edited.
    pub fn oversized_files(&self) -> Vec<Oversized> {
        let mut out: Vec<Oversized> = Vec::new();
        for s in &self.segments {
            let end = s.file_offset.saturating_add(s.len);
            match out.iter_mut().find(|o| o.path == s.path) {
                Some(o) => o.used = o.used.max(end),
                None => out.push(Oversized {
                    path: s.path.clone(),
                    used: end,
                    file_size: s.inode.size,
                }),
            }
        }
        out.retain(|o| o.file_size > o.used);
        out
    }
}

/// A flat file larger than the part of it the descriptor uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Oversized {
    pub path: String,
    /// End of the furthest extent that uses this file.
    pub used: u64,
    pub file_size: u64,
}

impl Oversized {
    /// Bytes of the file that the export leaves out.
    pub fn unused(&self) -> u64 {
        self.file_size - self.used
    }
}

fn join_vmfs(dir: &str, name: &str) -> String {
    if name.starts_with('/') {
        name.to_owned()
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

fn parent_dir(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit_once('/')
        .map_or("/", |(d, _)| if d.is_empty() { "/" } else { d })
}

fn file_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

/// Descriptors are small; anything bigger is data.
const DESCRIPTOR_MAX: u64 = 64 * 1024;

/// Read `inode` and parse it as a VMDK descriptor, or `None` if it is not
/// one. Trailing NUL padding (left by some copy tools) is ignored.
fn read_descriptor(fs: &Filesystem, inode: &Inode) -> Result<Option<vmdk::Descriptor>> {
    if inode.file_type != FileType::File || inode.size > DESCRIPTOR_MAX {
        return Ok(None);
    }
    let mut text = fs.read_all(inode, DESCRIPTOR_MAX)?;
    while text.last() == Some(&0) {
        text.pop();
    }
    if !vmdk::is_descriptor(&text) {
        return Ok(None);
    }
    vmdk::parse(&String::from_utf8_lossy(&text)).map(Some)
}

/// Find the file an extent line names. ESXi writes the exact name, but
/// descriptors of copied or renamed VMs often name a file that is not
/// there. Fallbacks, in order: the same name in another letter case;
/// `<descriptor name>-flat.vmdk`; the only `*-flat.vmdk` in the folder
/// whose size matches the extent. Each fallback adds a note.
fn resolve_extent(
    fs: &Filesystem,
    desc_path: &str,
    name: &str,
    len: u64,
    single_extent: bool,
    notes: &mut Vec<String>,
) -> Result<(String, Inode)> {
    let dir = parent_dir(desc_path);
    let wanted = join_vmfs(dir, name);
    let not_found = match fs.lookup(&wanted, true) {
        Ok(inode) => return Ok((wanted, inode)),
        Err(e @ Error::NotFound(_)) => e,
        Err(e) => return Err(e),
    };
    // A name with folders in it points elsewhere on purpose: no guessing.
    if name.contains('/') {
        return Err(not_found);
    }
    let Ok(dir_inode) = fs.lookup(dir, true) else {
        return Err(not_found);
    };
    let entries = fs.read_dir(&dir_inode)?;
    let mut found = |cand: &str, why: &str| -> Result<Option<(String, Inode)>> {
        let Some(e) = entries.iter().find(|e| e.name == cand) else {
            return Ok(None);
        };
        let inode = fs.inode(e.block_id)?;
        if inode.file_type != FileType::File {
            return Ok(None);
        }
        notes.push(format!(
            "{desc_path} names extent \"{name}\", which does not exist; using {} ({why})",
            join_vmfs(dir, cand)
        ));
        Ok(Some((join_vmfs(dir, cand), inode)))
    };

    if let Some(e) = entries
        .iter()
        .find(|e| e.name != name && e.name.eq_ignore_ascii_case(name))
        && let Some(hit) = found(&e.name.clone(), "same name, different case")?
    {
        return Ok(hit);
    }
    if single_extent {
        let stem = file_name(desc_path);
        let stem = stem.strip_suffix(".vmdk").unwrap_or(stem);
        if let Some(hit) = found(&format!("{stem}-flat.vmdk"), "flat file of this descriptor")? {
            return Ok(hit);
        }
        let flats: Vec<String> = entries
            .iter()
            .filter(|e| e.name.ends_with("-flat.vmdk"))
            .map(|e| e.name.clone())
            .collect();
        let mut sized = Vec::new();
        for f in &flats {
            if let Ok(i) = fs.lookup(&join_vmfs(dir, f), true)
                && i.size == len
            {
                sized.push(f.clone());
            }
        }
        if let [only] = sized.as_slice()
            && let Some(hit) = found(only, "the only flat file in the folder with the right size")?
        {
            return Ok(hit);
        }
        if !flats.is_empty() {
            return Err(Error::NotFound(format!(
                "{wanted} (named by {desc_path}); flat files in {dir}: {}",
                flats.join(", ")
            )));
        }
    }
    Err(not_found)
}

impl DiskSource {
    /// Open `path` for export. A VMDK text descriptor is followed to its
    /// flat extent(s) unless `follow_descriptor` is false. A directory is
    /// accepted if it holds exactly one disk (a VM folder with one disk).
    pub fn open(fs: &Filesystem, path: &str, follow_descriptor: bool) -> Result<Self> {
        let inode = fs.lookup(path, true)?;
        match inode.file_type {
            FileType::Directory => {
                if !follow_descriptor {
                    return Err(Error::Invalid(format!("{path} is a directory")));
                }
                let disks = disks_in(fs, path)?;
                return match disks.as_slice() {
                    [one] => {
                        let mut src = DiskSource::open(fs, one, true)?;
                        src.notes
                            .insert(0, format!("{path} is a folder; extracting its disk {one}"));
                        Ok(src)
                    }
                    [] => Err(Error::Invalid(format!(
                        "{path} is a directory with no virtual disks"
                    ))),
                    many => Err(Error::Invalid(format!(
                        "{path} is a directory with several disks; choose one: {}",
                        many.join(", ")
                    ))),
                };
            }
            FileType::Rdm => {
                return Err(Error::Unsupported(format!(
                    "{path} is a raw device mapping; its data is on another LUN, not on this datastore"
                )));
            }
            _ => {}
        }
        let whole = |path: &str, inode: Inode| DiskSource {
            size: inode.size,
            segments: vec![Segment {
                path: path.to_owned(),
                len: inode.size,
                file_offset: 0,
                inode,
            }],
            descriptor: None,
            notes: Vec::new(),
        };
        if !follow_descriptor {
            return Ok(whole(path, inode));
        }
        let name = file_name(path);
        let lower = name.to_ascii_lowercase();
        let dir = parent_dir(path);
        // A flat file given directly: go through its descriptor if there is
        // one that uses it, so the disk gets the descriptor's size and checks.
        if let Some(stem) = lower.strip_suffix("-flat.vmdk") {
            let desc_name = format!("{}.vmdk", &name[..stem.len()]);
            let desc_path = join_vmfs(dir, &desc_name);
            if let Ok(di) = fs.lookup(&desc_path, true)
                && let Ok(Some(d)) = read_descriptor(fs, &di)
                && d.extents.len() == 1
                && file_name(&d.extents[0].file).eq_ignore_ascii_case(name)
                && let Ok(mut src) = DiskSource::open(fs, &desc_path, true)
            {
                src.notes.insert(
                    0,
                    format!("{path} is the data of {desc_path}; using that descriptor"),
                );
                return Ok(src);
            }
            return Ok(whole(path, inode));
        }
        let desc = match read_descriptor(fs, &inode) {
            Ok(Some(d)) => d,
            Ok(None) | Err(Error::Invalid(_)) if lower.ends_with(".vmdk") => {
                // Not a descriptor we can read, but its flat file is next to
                // it: extract that rather than the small .vmdk itself.
                let flat = join_vmfs(dir, &format!("{}-flat.vmdk", &name[..name.len() - 5]));
                match fs.lookup(&flat, true) {
                    Ok(fi) if fi.file_type == FileType::File => {
                        let mut src = whole(&flat, fi);
                        src.notes.push(format!(
                            "{path} is not a VMDK descriptor this tool can read; \
                             extracting {flat} next to it"
                        ));
                        return Ok(src);
                    }
                    _ => return Ok(whole(path, inode)),
                }
            }
            Ok(None) => return Ok(whole(path, inode)),
            Err(e) => return Err(e),
        };
        let mut segments = Vec::new();
        let mut notes = Vec::new();
        let mut size = 0u64;
        let single = desc.extents.len() == 1;
        for e in &desc.extents {
            match &e.kind {
                ExtentKind::Vmfs | ExtentKind::Flat => {}
                ExtentKind::Other(k) if k.contains("SPARSE") => {
                    return Err(Error::Unsupported(format!(
                        "{path} is a {k} snapshot/delta disk (extent \"{}\"); consolidate the VM's \
                         snapshots first, or export the base disk",
                        e.file
                    )));
                }
                ExtentKind::Other(k) => {
                    return Err(Error::Unsupported(format!(
                        "{path}: extent type {k} (\"{}\") cannot be exported (RDM or unknown)",
                        e.file
                    )));
                }
            }
            let len = e
                .sectors
                .checked_mul(512)
                .ok_or_else(|| Error::Invalid("extent too large".into()))?;
            let (epath, einode) = resolve_extent(fs, path, &e.file, len, single, &mut notes)?;
            segments.push(Segment {
                path: epath,
                inode: einode,
                file_offset: e.offset * 512,
                len,
            });
            size += len;
        }
        Ok(DiskSource {
            segments,
            size,
            descriptor: Some(path.to_owned()),
            notes,
        })
    }
}

/// The virtual disks in a VM folder: VMDK descriptors that are not
/// snapshot deltas, sorted by name. Flat files whose descriptor is missing
/// are listed too, since they can be extracted on their own.
pub fn disks_in(fs: &Filesystem, dir: &str) -> Result<Vec<String>> {
    let dir_inode = fs.lookup(dir, true)?;
    let mut descs = Vec::new();
    let mut flats = Vec::new();
    for e in fs.read_dir(&dir_inode)? {
        if !e.name.ends_with(".vmdk") {
            continue;
        }
        let p = join_vmfs(dir, &e.name);
        let Ok(inode) = fs.inode(e.block_id) else {
            continue;
        };
        if e.name.ends_with("-flat.vmdk") {
            flats.push((e.name.clone(), p));
            continue;
        }
        if let Ok(Some(d)) = read_descriptor(fs, &inode)
            && d.extents
                .iter()
                .all(|x| matches!(x.kind, ExtentKind::Vmfs | ExtentKind::Flat))
        {
            descs.push((d, p));
        }
    }
    let mut out: Vec<String> = Vec::new();
    for (d, p) in &descs {
        out.push(p.clone());
        // Flat files this descriptor uses are covered by it.
        for x in &d.extents {
            let used = file_name(&x.file);
            flats.retain(|(n, _)| !n.eq_ignore_ascii_case(used));
        }
        let stem = file_name(p).strip_suffix(".vmdk").unwrap_or("");
        flats.retain(|(n, _)| *n != format!("{stem}-flat.vmdk"));
    }
    out.extend(flats.into_iter().map(|(_, p)| p));
    out.sort();
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Raw,
    Qcow2,
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub format: Format,
    pub cluster_bits: u32,
    pub progress: bool,
    pub overwrite: bool,
    /// Export even if a descriptor claims more sectors than its flat file
    /// holds, writing the missing part as zeros. Off by default: such a
    /// disk is truncated or damaged, and the result would be missing data.
    pub allow_short_extents: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ExportStats {
    pub virtual_size: u64,
    /// Bytes read from allocated blocks on the datastore.
    pub data_read: u64,
    /// Bytes skipped because they are unallocated on the datastore.
    pub holes: u64,
    pub output_size: u64,
}

enum Piece {
    Data(u64, Vec<u8>),
    Hole(u64, u64),
}

/// Walk the source's block mappings, sending data and holes in order. If you don't know where to go to, go where fashion sits...
fn produce(fs: &Filesystem, src: &DiskSource, send: &mut dyn FnMut(Piece) -> bool) -> Result<()> {
    let mut virt = 0u64;
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK);
    let mut buf_off = 0u64;
    macro_rules! flush {
        () => {
            if !buf.is_empty() {
                let full = std::mem::replace(&mut buf, Vec::with_capacity(CHUNK));
                if !send(Piece::Data(buf_off, full)) {
                    return Ok(());
                }
            }
        };
    }
    for seg in &src.segments {
        let mut pos = 0u64;
        while pos < seg.len {
            let fpos = seg.file_offset + pos;
            if fpos >= seg.inode.size {
                // Descriptor claims more than the flat file holds; export()
                // only gets here with allow_short_extents set: zeros.
                flush!();
                if !send(Piece::Hole(virt, seg.len - pos)) {
                    return Ok(());
                }
                virt += seg.len - pos;
                break;
            }
            let m = fs.map(&seg.inode, fpos)?;
            let want = m.len.min(seg.len - pos);
            match m.run {
                Run::Hole => {
                    flush!();
                    if !send(Piece::Hole(virt, want)) {
                        return Ok(());
                    }
                }
                _ => {
                    if buf.is_empty() {
                        buf_off = virt;
                    }
                    let n = want.min((CHUNK - buf.len()) as u64) as usize;
                    let start = buf.len();
                    buf.resize(start + n, 0);
                    match m.run {
                        Run::Volume(v) => fs.lvm().read_at(v, &mut buf[start..])?,
                        Run::Inline(o) => buf[start..].copy_from_slice(&seg.inode.inline[o..o + n]),
                        Run::Hole => unreachable!(),
                    }
                    pos += n as u64;
                    virt += n as u64;
                    if buf.len() >= CHUNK {
                        flush!();
                    }
                    continue;
                }
            }
            pos += want;
            virt += want;
        }
    }
    flush!();
    Ok(())
}

enum Sink {
    Raw { file: File, sparse: bool },
    Stdout(io::BufWriter<io::Stdout>, u64),
    Qcow2(Box<Qcow2Writer>),
}
//Have to send it somewhere
impl Sink {
    fn data(&mut self, off: u64, data: &[u8]) -> io::Result<()> {
        match self {
            Sink::Raw { file, sparse } => {
                for (i, piece) in data.chunks(SPARSE_GRAIN).enumerate() {
                    if *sparse && piece.iter().all(|&b| b == 0) {
                        continue;
                    }
                    file.write_all_at(piece, off + (i * SPARSE_GRAIN) as u64)?;
                }
                Ok(())
            }
            Sink::Stdout(w, written) => {
                w.write_all(data)?;
                *written = off + data.len() as u64;
                Ok(())
            }
            Sink::Qcow2(q) => q.write_at(off, data),
        }
    }

    fn hole(&mut self, off: u64, len: u64) -> io::Result<()> {
        if let Sink::Stdout(w, written) = self {
            let zeros = vec![0u8; CHUNK];
            let mut left = len;
            while left > 0 {
                let n = left.min(CHUNK as u64) as usize;
                w.write_all(&zeros[..n])?;
                left -= n as u64;
            }
            *written = off + len;
        }
        Ok(())
    }
}

struct Progress {
    enabled: bool,
    total: u64,
    start: Instant,
    last: Instant,
}

impl Progress {
    fn update(&mut self, done: u64, data: u64, force: bool) {
        if !self.enabled || (!force && self.last.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.last = Instant::now();
        let secs = self.start.elapsed().as_secs_f64().max(0.001);
        let pct = if self.total == 0 {
            100.0
        } else {
            done as f64 * 100.0 / self.total as f64
        };
        eprint!(
            "\r{:>6.2}%  {} / {}  ({} data, {}/s)   ",
            pct,
            human(done),
            human(self.total),
            human(data),
            human((data as f64 / secs) as u64)
        );
        if force {
            eprintln!();
        }
    }
}

pub fn human(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn partial_path(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".partial");
    PathBuf::from(s)
}

/// Export `src` to `out` (`-` for stdout, raw only).
pub fn export(
    fs: &Filesystem,
    src: &DiskSource,
    out: &Path,
    opts: &ExportOptions,
) -> Result<ExportStats> {
    let to_stdout = out.as_os_str() == "-";
    if to_stdout && opts.format != Format::Raw {
        return Err(Error::Invalid(
            "only raw format can be written to stdout".into(),
        ));
    }
    if to_stdout && io::stdout().is_terminal() {
        return Err(Error::Invalid(
            "refusing to write a disk image to a terminal".into(),
        ));
    }
    if !opts.allow_short_extents && src.missing() > 0 {
        let what = src.descriptor.as_deref().unwrap_or("disk");
        let list: Vec<String> = src
            .short_segments()
            .map(|s| {
                format!(
                    "  {}: descriptor needs {} bytes from offset {}, file has {} ({} missing)",
                    s.path,
                    s.len,
                    s.file_offset,
                    s.inode.size,
                    human(s.missing())
                )
            })
            .collect();
        return Err(Error::Corrupt(format!(
            "{what}: the descriptor claims more data than its flat extent file(s) hold; \
             the disk is truncated or damaged:\n{}\n\
             Use --allow-short-extents to extract anyway with the missing part written as zeros.",
            list.join("\n")
        )));
    }
    if !to_stdout && out.exists() && !opts.overwrite {
        return Err(Error::Invalid(format!(
            "{} already exists (use --force to overwrite)",
            out.display()
        )));
    }
    let tmp = partial_path(out);
    let mut sink = if to_stdout {
        Sink::Stdout(io::BufWriter::with_capacity(CHUNK, io::stdout()), 0)
    } else {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        match opts.format {
            Format::Raw => {
                file.set_len(src.size)?;
                Sink::Raw { file, sparse: true }
            }
            // qemu works in 512-byte sectors; round up like `qemu-img create`.
            Format::Qcow2 => Sink::Qcow2(Box::new(Qcow2Writer::new(
                file,
                src.size.next_multiple_of(512),
                opts.cluster_bits,
            )?)),
        }
    };

    let mut stats = ExportStats {
        virtual_size: src.size,
        ..Default::default()
    };
    let mut progress = Progress {
        enabled: opts.progress,
        total: src.size,
        start: Instant::now(),
        last: Instant::now() - Duration::from_secs(1),
    };

    let result: Result<()> = std::thread::scope(|scope| {
        let (tx, rx) = sync_channel::<Result<Piece>>(8);
        let reader = scope.spawn(move || {
            let r = produce(fs, src, &mut |p| tx.send(Ok(p)).is_ok());
            if let Err(e) = r {
                let _ = tx.send(Err(e));
            }
        });
        let mut done = 0u64;
        let mut outcome = Ok(());
        for piece in rx {
            let r = match piece {
                Ok(Piece::Data(off, data)) => {
                    stats.data_read += data.len() as u64;
                    done = off + data.len() as u64;
                    sink.data(off, &data).map_err(Error::from)
                }
                Ok(Piece::Hole(off, len)) => {
                    stats.holes += len;
                    done = off + len;
                    sink.hole(off, len).map_err(Error::from)
                }
                Err(e) => Err(e),
            };
            if let Err(e) = r {
                outcome = Err(e);
                break;
            }
            progress.update(done, stats.data_read, false);
        }
        // Dropping the receiver (end of loop) makes the reader stop.
        reader.join().expect("reader thread panicked");
        if outcome.is_ok() {
            progress.update(src.size, stats.data_read, true);
        }
        outcome
    });

    let finish = result.and_then(|()| -> Result<u64> {
        match sink {
            Sink::Raw { file, .. } => {
                file.sync_all()?;
                Ok(file.metadata()?.len())
            }
            Sink::Stdout(mut w, written) => {
                // `produce` covers the whole disk with data or holes.
                debug_assert_eq!(written, src.size);
                w.flush()?;
                Ok(src.size)
            }
            Sink::Qcow2(q) => Ok(q.finish()?.metadata()?.len()),
        }
    });
    match finish {
        Ok(size) => {
            stats.output_size = size;
            if !to_stdout {
                std::fs::rename(&tmp, out)?;
            }
            Ok(stats)
        }
        Err(e) => {
            if !to_stdout {
                let _ = std::fs::remove_file(&tmp);
            }
            Err(e)
        }
    }
}
