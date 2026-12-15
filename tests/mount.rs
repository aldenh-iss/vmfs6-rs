// Used for tests that mount VMFS6 disk images via FUSE. The tests verify that the mounted filesystem
// serves the expected contents of the original VMFS6 files.

mod common;

use std::os::unix::fs::FileExt;
use std::path::Path;

use common::{Partition, standard};
use vmfs6::Filesystem;
use vmfs6::mount::{MountOptions, spawn};

fn fuse_available() -> bool {
    let dev = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .is_ok();
    let helper = ["fusermount3", "fusermount"].iter().any(|h| {
        std::process::Command::new(h)
            .arg("-V")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    dev && helper
}

#[test]
fn fuse_mount_serves_files() {
    if !fuse_available() {
        eprintln!("FUSE not available (/dev/fuse or fusermount3 missing); skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Gpt, &[4, 6]);
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let session = spawn(
        fs,
        &mnt,
        &MountOptions {
            allow_other: false,
            threads: 4,
        },
    )
    .unwrap();

    for (path, exp) in &std.files {
        let p = mnt.join(path.trim_start_matches('/'));
        let f = std::fs::File::open(&p).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(f.metadata().unwrap().len(), exp.size, "{path}");
        for (o, d) in &exp.chunks {
            let start = o.saturating_sub(3000);
            let len = (d.len() as u64 + 6000).min(exp.size - start) as usize;
            let mut buf = vec![0u8; len];
            f.read_exact_at(&mut buf, start).unwrap();
            assert!(buf == exp.bytes(start, len), "{path}: mismatch near {o:#x}");
        }
    }

    let mut names: Vec<String> = std::fs::read_dir(mnt.join("many"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names.len(), 40);
    assert_eq!(names[39], "f39");

    assert!(mnt.join("vm1").is_dir());
    assert_eq!(
        std::fs::read_link(mnt.join("link-vm1")).unwrap(),
        Path::new("vm1")
    );
    assert_eq!(
        std::fs::read(mnt.join("link-vm1/up-link")).unwrap(),
        b"hello from an inline VMFS6 file\n"
    );

    // Read-only, RDM data unavailable, missing names.
    assert!(std::fs::write(mnt.join("new.txt"), b"x").is_err());
    assert!(
        std::fs::OpenOptions::new()
            .write(true)
            .open(mnt.join("inline.txt"))
            .is_err()
    );
    assert!(std::fs::read(mnt.join("rdm.vmdk")).is_err());
    assert!(!mnt.join("nope").exists());

    session.umount_and_join().unwrap();
    assert!(!mnt.join("vm1").exists(), "still mounted");
}
