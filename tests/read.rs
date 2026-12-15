// Used for tests that read files from VMFS6 disk images. The tests verify that the contents of the files match the expected contents of the original VMFS6 files.

mod common;

use common::{BS, Expect, Partition, SEG, pattern, standard};
use vmfs6::Filesystem;
use vmfs6::error::Error;

fn check_file(fs: &Filesystem, path: &str, exp: &Expect) {
    let inode = fs
        .lookup(path, true)
        .unwrap_or_else(|e| panic!("{path}: {e}"));
    assert_eq!(inode.size, exp.size, "{path} size");
    // Read windows around every chunk boundary, plus the start and end.
    let mut points = vec![0, exp.size.saturating_sub(1)];
    for (o, d) in &exp.chunks {
        points.extend([
            o.saturating_sub(1),
            *o,
            o + d.len() as u64 - 1,
            o + d.len() as u64,
        ]);
    }
    for p in points {
        let start = p.saturating_sub(5000).min(exp.size);
        let len = (10_000u64).min(exp.size - start) as usize;
        let mut buf = vec![0xAAu8; len];
        let n = fs.read_at(&inode, start, &mut buf).unwrap();
        assert_eq!(n, len, "{path} short read at {start}");
        assert!(
            buf == exp.bytes(start, len),
            "{path}: mismatch in window at {start:#x}"
        );
    }
    if exp.size <= 16 << 20 {
        let all = fs.read_all(&inode, 16 << 20).unwrap();
        assert!(
            all == exp.bytes(0, exp.size as usize),
            "{path}: full read mismatch"
        );
    }
}

fn check_all(part: Partition, segments: &[u64]) {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), part, segments);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    assert_eq!(fs.info.label, "testds");
    assert_eq!(fs.info.block_size, BS);
    for (path, exp) in &std.files {
        check_file(&fs, path, exp);
    }
}

#[test]
fn raw_partition() {
    check_all(Partition::Raw, &[10]);
}

#[test]
fn mbr_disk() {
    check_all(Partition::Mbr, &[10]);
}

#[test]
fn gpt_disk() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Gpt, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    assert_eq!(
        fs.lvm().extents[0].scheme,
        vmfs6::device::PartitionScheme::Gpt
    );
    assert_eq!(fs.lvm().extents[0].partition_offset, 1 << 20);
    for (path, exp) in &std.files {
        check_file(&fs, path, exp);
    }
}

#[test]
fn multi_extent() {
    check_all(Partition::Gpt, &[4, 6]);
}

#[test]
fn extents_given_in_any_order_and_missing_extent() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[4, 6]);
    let p = &std.image.paths;
    let fs = Filesystem::open(&[&p[1], &p[0]], false).unwrap();
    check_file(&fs, "/lfb.bin", &std.files["/lfb.bin"]);

    let err = Filesystem::open(&[&p[0]], false).unwrap_err();
    assert!(err.to_string().contains("extent"), "{err}");

    // With only the first extent, data there is readable and data on the
    // missing extent is reported as an error (not a crash).
    let fs = Filesystem::open(&[&p[0]], true).unwrap();
    check_file(&fs, "/fb-direct.bin", &std.files["/fb-direct.bin"]);
    let lfb = fs.lookup("/lfb.bin", true).unwrap();
    let mut buf = [0u8; 16];
    assert!(fs.read_at(&lfb, 0, &mut buf).is_err());

    let err = Filesystem::open(&[&p[0], &p[0]], false).unwrap_err();
    assert!(err.to_string().contains("overlap"), "{err}");
}

#[test]
fn reads_spanning_extents() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Mbr, &[4, 6]);
    let boundary = 4 * SEG;
    let d = pattern(77, 8192);
    std.image.dev_write(boundary - 4096, &d);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let mut buf = vec![0u8; 8192];
    fs.lvm().read_at(boundary - 4096, &mut buf).unwrap();
    assert_eq!(buf, d);
}

#[test]
fn directories_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();

    let names: Vec<String> = fs
        .read_dir(&fs.root().unwrap())
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    for n in [
        ".",
        "..",
        ".fdc.sf",
        ".sbc.sf",
        "inline.txt",
        "vm1",
        "many",
        "lfb.bin",
    ] {
        assert!(names.iter().any(|x| x == n), "missing {n} in {names:?}");
    }

    let many = fs.read_dir(&fs.lookup("/many", true).unwrap()).unwrap();
    assert_eq!(
        many.len(),
        42,
        "{:?}",
        many.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    let f39 = fs.lookup("/many/f39", true).unwrap();
    assert_eq!(fs.read_all(&f39, 100).unwrap(), b"file number 39\n");

    // Sub-block directory, symlinks, "..", and redundant slashes.
    let a = fs.lookup("/link-vm1//vm1.vmdk", true).unwrap();
    let b = fs.lookup("vm1/vm1.vmdk", true).unwrap();
    assert_eq!(a.id, b.id);
    let up = fs.lookup("/vm1/up-link", true).unwrap();
    assert_eq!(
        fs.read_all(&up, 100).unwrap(),
        b"hello from an inline VMFS6 file\n"
    );
    let link = fs.lookup("/vm1/up-link", false).unwrap();
    assert_eq!(fs.read_link(&link).unwrap(), "../inline.txt");
    assert_eq!(fs.lookup("/vm1/../many/./f00", true).unwrap().size, 14);

    assert!(matches!(fs.lookup("/nope", true), Err(Error::NotFound(_))));
    assert!(matches!(
        fs.lookup("/inline.txt/x", true),
        Err(Error::NotADirectory(_))
    ));
}

#[test]
fn usage_counts() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let u = fs.usage().unwrap();
    assert_eq!(u.total_blocks, std.image.total_blocks());
    assert_eq!(u.total_blocks - u.free_blocks, std.image.fb_used());
    assert_eq!(u.total_inodes, 128);
}

#[test]
fn rejects_non_vmfs_and_wrong_version() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("zero.img");
    std::fs::File::create(&p)
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    let err = Filesystem::open(&[&p], false).unwrap_err();
    assert!(err.to_string().contains("no VMFS volume"), "{err}");

    let std = standard(dir.path(), Partition::Raw, &[10]);
    use std::os::unix::fs::FileExt;
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&std.image.paths[0])
        .unwrap();
    f.write_all_at(&5u32.to_le_bytes(), 0x10_0000 + 4).unwrap();
    let err = Filesystem::open(&std.image.paths, false).unwrap_err();
    assert!(matches!(err, Error::Unsupported(_)), "{err}");
}

#[test]
fn corrupt_metadata_is_an_error_not_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let mut inode = fs.lookup("/fb-direct.bin", true).unwrap();
    let mut buf = vec![0u8; 4096];

    // Wild block pointers and sizes far beyond the direct block array.
    inode.size = u64::MAX / 2;
    assert!(fs.read_at(&inode, 400 * BS, &mut buf).is_err());
    inode.blocks[0] = vmfs6::block::BlockId::file(0x3ff_ffff); // ~64 TiB: beyond the volume
    assert!(fs.read_at(&inode, 0, &mut buf).is_err());
    inode.blk_size = 0;
    assert!(fs.read_at(&inode, 0, &mut buf).is_err());

    // Inline inode whose size exceeds the inline area: the C code
    // overflowed a buffer here.
    let mut raw = vec![0u8; 0x2000];
    raw[0..4].copy_from_slice(&0x10c0_0001u32.to_le_bytes());
    raw[0x1014..0x101c].copy_from_slice(&1_000_000u64.to_le_bytes());
    raw[0x1044..0x1048].copy_from_slice(&4305u32.to_le_bytes());
    assert!(vmfs6::inode::Inode::parse(&raw).is_err());

    // Directory data with a page map that never terminates.
    let mut d = vec![0u8; 0x13000];
    d[0x10040..0x10050].fill(0x00); // every page "absent"
    assert!(vmfs6::dir::parse_dir(&d).is_empty());
    let mut d = vec![0xffu8; 0x13000];
    d[0x10040..0x10050].fill(0x11);
    let _ = vmfs6::dir::parse_dir(&d);
}

/// Writes the standard test image to $VMFS6_TEST_IMAGE_DIR for manual
/// inspection or comparison with other tools:
/// `VMFS6_TEST_IMAGE_DIR=/tmp/img cargo test --test read -- --ignored write_test_image`
#[test]
#[ignore]
fn write_test_image() {
    let dir = std::env::var("VMFS6_TEST_IMAGE_DIR").expect("set VMFS6_TEST_IMAGE_DIR");
    std::fs::create_dir_all(&dir).unwrap();
    standard(std::path::Path::new(&dir), Partition::Raw, &[10]);
}
