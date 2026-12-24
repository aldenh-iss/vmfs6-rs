// Used for tests that export VMFS6 disk images to other formats (qcow2, raw). The tests
// verify that the exported images match the expected contents of the original VMFS6 files.

mod common;

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use common::{BS, Expect, Partition, THIN_SIZE, standard};
use vmfs6::Filesystem;
use vmfs6::export::{DiskSource, ExportOptions, Format, export};

/// Minimal independent qcow2 reader used to verify exported images.
struct Qcow2 {
    f: File,
    cluster_bits: u32,
    size: u64,
    l1: Vec<u64>,
}

impl Qcow2 {
    fn open(p: &Path) -> Qcow2 {
        let f = File::open(p).unwrap();
        let mut h = [0u8; 104];
        f.read_exact_at(&mut h, 0).unwrap();
        let be32 = |o: usize| u32::from_be_bytes(h[o..o + 4].try_into().unwrap());
        let be64 = |o: usize| u64::from_be_bytes(h[o..o + 8].try_into().unwrap());
        assert_eq!(be32(0), 0x514649fb);
        assert_eq!(be32(4), 3);
        let l1_size = be32(36) as usize;
        let mut l1b = vec![0u8; l1_size * 8];
        f.read_exact_at(&mut l1b, be64(40)).unwrap();
        let l1 = l1b
            .chunks(8)
            .map(|c| u64::from_be_bytes(c.try_into().unwrap()))
            .collect();
        Qcow2 {
            f,
            cluster_bits: be32(20),
            size: be64(24),
            l1,
        }
    }

    fn read(&self, off: u64, len: usize) -> Vec<u8> {
        let cs = 1u64 << self.cluster_bits;
        let per_l2 = cs / 8;
        let mut out = vec![0u8; len];
        let mut pos = off;
        while pos < off + len as u64 {
            let ci = pos / cs;
            let co = pos % cs;
            let n = ((cs - co) as usize).min((off + len as u64 - pos) as usize);
            let l2 = self.l1[(ci / per_l2) as usize] & 0x00ff_ffff_ffff_fe00;
            if l2 != 0 {
                let mut e = [0u8; 8];
                self.f
                    .read_exact_at(&mut e, l2 + (ci % per_l2) * 8)
                    .unwrap();
                let d = u64::from_be_bytes(e) & 0x00ff_ffff_ffff_fe00;
                if d != 0 {
                    let o = (pos - off) as usize;
                    self.f.read_exact_at(&mut out[o..o + n], d + co).unwrap();
                }
            }
            pos += n as u64;
        }
        out
    }
}

fn qemu_img() -> bool {
    Command::new("qemu-img")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn qemu_check(p: &Path) {
    if !qemu_img() {
        eprintln!("qemu-img not found; skipping qemu-img check");
        return;
    }
    let out = Command::new("qemu-img")
        .args(["check", "-f", "qcow2"])
        .arg(p)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "qemu-img check failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn opts(format: Format, cluster_bits: u32) -> ExportOptions {
    ExportOptions {
        format,
        cluster_bits,
        progress: false,
        overwrite: false,
        allow_short_extents: false,
    }
}

fn verify_windows(q: &Qcow2, exp: &Expect) {
    assert_eq!(q.size, exp.size.next_multiple_of(512));
    for (o, d) in &exp.chunks {
        let start = o.saturating_sub(70_000);
        let len = (d.len() as u64 + 140_000).min(exp.size - start) as usize;
        assert!(
            q.read(start, len) == exp.bytes(start, len),
            "mismatch near {o:#x}"
        );
    }
}

#[test]
fn thin_3tib_disk_via_descriptor_to_qcow2() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Gpt, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let src = DiskSource::open(&fs, "/vm1/vm1.vmdk", true).unwrap();
    assert_eq!(src.size, THIN_SIZE);
    assert_eq!(src.segments[0].path, "/vm1/vm1-flat.vmdk");

    let out = dir.path().join("vm1.qcow2");
    let stats = export(&fs, &src, &out, &opts(Format::Qcow2, 16)).unwrap();
    assert_eq!(stats.data_read, 4 * BS);
    assert_eq!(stats.holes, THIN_SIZE - 4 * BS);
    // Four 1 MiB blocks of data: the image must stay small.
    assert!(stats.output_size < 8 << 20, "output {}", stats.output_size);
    assert!(!dir.path().join("vm1.qcow2.partial").exists());

    let q = Qcow2::open(&out);
    verify_windows(&q, &std.files["/vm1/vm1-flat.vmdk"]);
    qemu_check(&out);
}

#[test]
fn every_layout_to_raw_and_qcow2() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Mbr, &[4, 6]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    for (path, exp) in &std.files {
        if exp.size > 1 << 30 {
            continue;
        }
        let name = path.trim_start_matches('/').replace('/', "_");
        let src = DiskSource::open(&fs, path, false).unwrap();

        let raw = dir.path().join(format!("{name}.raw"));
        export(&fs, &src, &raw, &opts(Format::Raw, 16)).unwrap();
        let data = std::fs::read(&raw).unwrap();
        assert!(
            data == exp.bytes(0, exp.size as usize),
            "{path}: raw export mismatch"
        );

        for bits in [9, 16, 21] {
            let q = dir.path().join(format!("{name}.{bits}.qcow2"));
            export(&fs, &src, &q, &opts(Format::Qcow2, bits)).unwrap();
            let r = Qcow2::open(&q);
            assert_eq!(r.size, exp.size.next_multiple_of(512));
            assert!(
                r.read(0, exp.size as usize) == exp.bytes(0, exp.size as usize),
                "{path}: qcow2/{bits} mismatch"
            );
            qemu_check(&q);
            if bits == 16 && qemu_img() && exp.size % 512 == 0 {
                let out = Command::new("qemu-img")
                    .args(["compare", "-f", "qcow2", "-F", "raw"])
                    .arg(&q)
                    .arg(&raw)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{path}: qemu-img compare: {}",
                    String::from_utf8_lossy(&out.stdout)
                );
            }
        }
    }
}

#[test]
fn large_sparse_file_to_qcow2() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let src = DiskSource::open(&fs, "/pb-single.bin", true).unwrap();
    let out = dir.path().join("pb.qcow2");
    export(&fs, &src, &out, &opts(Format::Qcow2, 16)).unwrap();
    verify_windows(&Qcow2::open(&out), &std.files["/pb-single.bin"]);
    qemu_check(&out);
}

#[test]
fn refuses_snapshots_rdm_and_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();

    let err = DiskSource::open(&fs, "/vm1/vm1-000001.vmdk", true).unwrap_err();
    assert!(err.to_string().contains("snapshot"), "{err}");
    let err = DiskSource::open(&fs, "/rdm.vmdk", true).unwrap_err();
    assert!(err.to_string().contains("raw device mapping"), "{err}");
    // Folders: only with descriptor following, and only if they hold a disk.
    assert!(DiskSource::open(&fs, "/vm1", false).is_err());
    let err = DiskSource::open(&fs, "/many", true).unwrap_err();
    assert!(err.to_string().contains("no virtual disks"), "{err}");

    // The descriptor itself can still be extracted verbatim.
    let src = DiskSource::open(&fs, "/vm1/vm1.vmdk", false).unwrap();
    assert!(src.size < 1000);

    let out = dir.path().join("exists.qcow2");
    std::fs::write(&out, b"keep me").unwrap();
    let src = DiskSource::open(&fs, "/inline.txt", true).unwrap();
    assert!(export(&fs, &src, &out, &opts(Format::Qcow2, 16)).is_err());
    assert_eq!(std::fs::read(&out).unwrap(), b"keep me");
}

/// Descriptors that do not name their flat file exactly still find it,
/// and say how they did.
#[test]
fn descriptor_extent_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let cases = [
        // (input, flat file it must resolve to, words the note must contain)
        (
            "/vm-renamed/renamed.vmdk",
            "/vm-renamed/renamed-flat.vmdk",
            Some("flat file of this descriptor"),
        ),
        (
            "/vm-two/disk2.vmdk",
            "/vm-two/data-flat.vmdk",
            Some("different case"),
        ),
        ("/vm-two/padded.vmdk", "/vm-two/padded-flat.vmdk", None),
        (
            "/vm-orphan/orphan.vmdk",
            "/vm-orphan/other-flat.vmdk",
            Some("right size"),
        ),
        // A folder with one disk extracts that disk.
        (
            "/vm-renamed",
            "/vm-renamed/renamed-flat.vmdk",
            Some("is a folder"),
        ),
        ("/vm1/", "/vm1/vm1-flat.vmdk", Some("is a folder")),
    ];
    for (input, flat, note) in cases {
        let src = DiskSource::open(&fs, input, true).unwrap_or_else(|e| panic!("{input}: {e}"));
        assert!(src.descriptor.is_some(), "{input}: descriptor not followed");
        assert_eq!(src.segments.len(), 1, "{input}");
        assert_eq!(src.segments[0].path, flat, "{input}");
        match note {
            Some(words) => assert!(
                src.notes.iter().any(|n| n.contains(words)),
                "{input}: notes {:?} lack {words:?}",
                src.notes
            ),
            None => assert!(src.notes.is_empty(), "{input}: {:?}", src.notes),
        }
    }

    // A flat file given directly goes through its descriptor.
    let src = DiskSource::open(&fs, "/vm1/vm1-flat.vmdk", true).unwrap();
    assert_eq!(src.descriptor.as_deref(), Some("/vm1/vm1.vmdk"));
    assert_eq!(src.segments[0].path, "/vm1/vm1-flat.vmdk");
    assert!(
        src.notes[0].contains("using that descriptor"),
        "{:?}",
        src.notes
    );
    // ...but not with --no-follow-descriptor, and not when no descriptor uses it.
    let src = DiskSource::open(&fs, "/vm1/vm1-flat.vmdk", false).unwrap();
    assert!(src.descriptor.is_none() && src.notes.is_empty());
    let src = DiskSource::open(&fs, "/vm-orphan/other-flat.vmdk", true).unwrap();
    assert!(src.descriptor.is_none() && src.notes.is_empty());

    // A .vmdk that is not a descriptor: its flat file is extracted instead.
    let src = DiskSource::open(&fs, "/vm-bad-desc/bad.vmdk", true).unwrap();
    assert_eq!(src.segments[0].path, "/vm-bad-desc/bad-flat.vmdk");
    assert_eq!(src.size, BS);
    assert!(
        src.notes[0].contains("not a VMDK descriptor"),
        "{:?}",
        src.notes
    );

    // The resolved disk extracts with the flat file's data.
    let src = DiskSource::open(&fs, "/vm-renamed/renamed.vmdk", true).unwrap();
    let out = dir.path().join("renamed.raw");
    export(&fs, &src, &out, &opts(Format::Raw, 16)).unwrap();
    let exp = &std.files["/vm-renamed/renamed-flat.vmdk"];
    assert!(std::fs::read(&out).unwrap() == exp.bytes(0, exp.size as usize));

    // A folder with several disks names them instead of guessing.
    let err = DiskSource::open(&fs, "/vm-two", true)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("/vm-two/disk2.vmdk") && err.contains("/vm-two/padded.vmdk"),
        "{err}"
    );
    assert_eq!(
        vmfs6::export::disks_in(&fs, "/vm-two").unwrap(),
        ["/vm-two/disk2.vmdk", "/vm-two/padded.vmdk"]
    );
}
