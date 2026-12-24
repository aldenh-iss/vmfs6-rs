// Robustness test: corrupt the metadata of a generated datastore at random and
// check that the reader returns errors instead of panicking.
//
// Each iteration changes a few bytes in the image, opens it and walks the
// whole tree (listing directories, statting, mapping and reading files,
// opening VMDK descriptors, computing usage), then restores the bytes.
//
// Set VMFS6_CORRUPT_ITERS to run more iterations (default 300) and
// VMFS6_CORRUPT_SEED to reproduce a run.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{Partition, standard};
use vmfs6::Filesystem;
use vmfs6::export::{DiskSource, ExportOptions, Format, export};
use vmfs6::inode::{FileType, Inode};

const PAGE: u64 = 4096;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Pages of `path` that hold metadata. File contents in the fixture are
/// dense pseudo-random data; metadata pages are mostly zeros. Only the
/// allocated regions of the sparse image are read.
fn metadata_pages(path: &PathBuf) -> Vec<u64> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
    }
    const SEEK_DATA: i32 = 3;
    const SEEK_HOLE: i32 = 4;

    let f = std::fs::File::open(path).unwrap();
    let fd = f.as_raw_fd();
    let len = f.metadata().unwrap().len() as i64;
    let mut pages = Vec::new();
    let mut buf = vec![0u8; PAGE as usize];
    let mut pos = 0i64;
    while pos < len {
        // SAFETY: lseek on a file descriptor we own; it fails cleanly
        // (ENXIO) when there is no data past `pos`.
        let data = unsafe { lseek(fd, pos, SEEK_DATA) };
        if data < 0 {
            break;
        }
        let hole = unsafe { lseek(fd, data, SEEK_HOLE) };
        let hole = if hole < 0 { len } else { hole };
        let mut page = data as u64 & !(PAGE - 1);
        while (page as i64) < hole {
            let n = f.read_at(&mut buf, page).unwrap();
            let zeros = buf[..n].iter().filter(|&&b| b == 0).count();
            if zeros < n && zeros * 4 > n {
                pages.push(page);
            }
            page += PAGE;
        }
        pos = hole;
    }
    pages
}

/// Values that tend to reach edge cases in sizes, counts and offsets. Well kinda arbitrary, but useful for testing.
const INTERESTING: [u64; 10] = [
    0,
    1,
    0x7f,
    0xff,
    0xffff,
    0x8000_0000,
    0xffff_ffff,
    0x1_0000_0000,
    0x7fff_ffff_ffff_ffff,
    u64::MAX,
];

/// Change a few bytes in `page`, near bytes that are already non-zero so the
/// change usually lands in a field the reader uses. Returns the original
/// bytes to restore.
fn mutate(f: &std::fs::File, page: u64, rng: &mut Rng) -> Vec<(u64, Vec<u8>)> {
    let mut buf = vec![0u8; PAGE as usize];
    f.read_exact_at(&mut buf, page).unwrap();
    let used: Vec<u64> = (0..PAGE).filter(|&i| buf[i as usize] != 0).collect();
    let mut saved = Vec::new();
    for _ in 0..1 + rng.below(3) {
        // An 8-byte-aligned spot at or next to a non-zero byte.
        let near = used[rng.below(used.len() as u64) as usize] & !7;
        let spot = (near + rng.below(3) * 8).saturating_sub(8).min(PAGE - 8);
        let (off, new): (u64, Vec<u8>) = match rng.below(4) {
            // Flip one bit.
            0 => {
                let off = page + spot + rng.below(8);
                let mut b = [0u8];
                f.read_exact_at(&mut b, off).unwrap();
                (off, vec![b[0] ^ (1 << rng.below(8))])
            }
            // Random byte.
            1 => (page + spot + rng.below(8), vec![rng.next() as u8]),
            // Interesting 32-bit value.
            2 => {
                let v = INTERESTING[rng.below(INTERESTING.len() as u64) as usize] as u32;
                (page + spot + rng.below(2) * 4, v.to_le_bytes().to_vec())
            }
            // Interesting 64-bit value.
            _ => {
                let v = INTERESTING[rng.below(INTERESTING.len() as u64) as usize];
                (page + spot, v.to_le_bytes().to_vec())
            }
        };
        let mut old = vec![0u8; new.len()];
        f.read_exact_at(&mut old, off).unwrap();
        f.write_all_at(&new, off).unwrap();
        saved.push((off, old));
    }
    saved
}

/// Exercise every read path on the (possibly corrupt) image. Errors are
/// fine; only panics count as failures.
/// The `extract`-th file reached (counting from 1; 0 for none) is also
/// extracted; one per call keeps the test fast.
/// Returns how many files and symlinks were reached, or `None` if the
/// volume did not open.
fn exercise(paths: &[PathBuf], out_dir: &Path, extract: usize) -> Option<usize> {
    let fs = Filesystem::open(paths, true).ok()?;
    let _ = fs.usage();
    let Ok(root) = fs.root() else {
        return Some(0);
    };
    let mut files = 0;
    let mut seen = HashSet::new();
    let mut stack: Vec<(String, Inode, usize)> = vec![(String::new(), root, 0)];
    let mut visited = 0;
    while let Some((path, dir, depth)) = stack.pop() {
        visited += 1;
        if visited > 500 || depth > 8 || !seen.insert(dir.id) {
            continue;
        }
        let Ok(entries) = fs.read_dir(&dir) else {
            continue;
        };
        for e in entries.into_iter().take(200) {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let child_path = format!("{path}/{}", e.name);
            let _ = fs.lookup(&child_path, true);
            let Ok(inode) = fs.inode(e.block_id) else {
                continue;
            };
            if inode.file_type != FileType::Directory {
                files += 1;
            }
            match inode.file_type {
                FileType::Directory => stack.push((child_path, inode, depth + 1)),
                FileType::Symlink => {
                    let _ = fs.read_link(&inode);
                }
                _ => {
                    let mut buf = vec![0u8; 8192];
                    for pos in [
                        0,
                        inode.size / 2,
                        inode.size.saturating_sub(100),
                        inode.size,
                    ] {
                        let _ = fs.map(&inode, pos);
                        let _ = fs.read_at(&inode, pos, &mut buf);
                    }
                    let _ = fs.read_all(&inode, 1 << 20);
                    if e.name.ends_with(".vmdk") {
                        let _ = DiskSource::open(&fs, &child_path, true);
                    }
                    // Skip big files: the fixture's VM disk is a 3 TiB thin file.
                    if files == extract
                        && inode.size <= 4 << 20
                        && let Ok(src) = DiskSource::open(&fs, &child_path, false)
                        && src.size <= 4 << 20
                    {
                        let opts = ExportOptions {
                            format: if files % 2 == 0 {
                                Format::Qcow2
                            } else {
                                Format::Raw
                            },
                            cluster_bits: 16,
                            progress: false,
                            overwrite: true,
                            allow_short_extents: true,
                        };
                        let _ = export(&fs, &src, &out_dir.join("out.img"), &opts);
                    }
                }
            }
        }
    }
    Some(files)
}

#[test]
fn corrupt_metadata_never_panics() {
    let iters: u64 = std::env::var("VMFS6_CORRUPT_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let seed: u64 = std::env::var("VMFS6_CORRUPT_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed_1234_abcd_ef01);

    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Gpt, &[10]);
    let paths = std.image.paths.clone();
    let path = paths[0].clone();
    let pages = metadata_pages(&path);
    assert!(!pages.is_empty());
    // Extraction syncs its output; on tmpfs that costs nothing.
    let out = tempfile::tempdir_in("/dev/shm")
        .or_else(|_| tempfile::tempdir())
        .unwrap();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();

    // The untouched image must open and the walk must reach every file, or
    // the corruption loop below would test nothing.
    let reached = exercise(&paths, out.path(), 0).expect("clean image must open");
    assert!(
        reached >= std.files.len(),
        "walk reached {reached} of {} files",
        std.files.len()
    );

    // Record where each panic happened instead of printing it.
    let last_panic: Arc<Mutex<Option<String>>> = Arc::default();
    let hook_slot = last_panic.clone();
    let prev_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| info.payload().downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        *hook_slot.lock().unwrap() = Some(format!("{loc}: {msg}"));
    }));

    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    // Panic site -> (count, first iteration that hit it).
    let mut panics: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let (mut open_failed, mut fewer_files) = (0u64, 0u64);
    for i in 0..iters {
        let page = pages[rng.below(pages.len() as u64) as usize];
        let saved = mutate(&file, page, &mut rng);
        let pick = 1 + rng.below(reached as u64) as usize;
        match panic::catch_unwind(AssertUnwindSafe(|| exercise(&paths, out.path(), pick))) {
            Ok(None) => open_failed += 1,
            Ok(Some(n)) if n < reached => fewer_files += 1,
            Ok(Some(_)) => {}
            Err(_) => {
                let site = last_panic.lock().unwrap().take().unwrap_or_default();
                panics.entry(site).or_insert((0, i)).0 += 1;
            }
        }
        for (off, old) in saved.iter().rev() {
            file.write_all_at(old, *off).unwrap();
        }
    }
    panic::set_hook(prev_hook);
    eprintln!(
        "{iters} iterations over {} metadata pages: open failed {open_failed}, \
         fewer files reached {fewer_files}, panics {}",
        pages.len(),
        panics.values().map(|v| v.0).sum::<u64>()
    );

    if !panics.is_empty() {
        let mut report = format!(
            "{} distinct panic(s) in {iters} iterations (seed {seed}):\n",
            panics.len()
        );
        for (site, (n, first)) in &panics {
            report += &format!("  {n:>4}x  first at iteration {first}: {site}\n");
        }
        panic!("{report}");
    }
}
