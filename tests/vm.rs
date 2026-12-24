// Tests for `vmfs6 vm show` and `vmfs6 vm convert`, run through the binary.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::{Partition, standard};

fn vmfs6(image: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vmfs6"))
        .arg("-d")
        .arg(image)
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn show_and_convert() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Gpt, &[10]);
    let img = &std.image.paths[0];

    // show: settings, the disk mapped from its ESXi path, the CD-ROM left out.
    let o = vmfs6(img, &["vm", "show", "/vm1"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    for want in [
        "/vm1/vm1.vmx",
        "vm one",
        "4096 MiB",
        "UEFI",
        "debian12-64 (Proxmox ostype l26)",
        "vmxnet3 00:0c:29:01:02:03",
        "Disk scsi0:0 (pvscsi): /vm1/vm1.vmdk, 3.0 TiB",
    ] {
        assert!(t.contains(want), "missing {want:?} in:\n{t}");
    }
    assert!(!t.contains("debian.iso"), "{t}");

    // show reports a disk on another datastore instead of failing.
    let t = text(&vmfs6(img, &["vm", "show", "/vm-two/two.vmx"]));
    assert!(t.contains("on datastore elsewhere, not this one"), "{t}");
    assert!(t.contains("note:"), "{t}");

    // convert for QEMU: image + start script + copy of the .vmx.
    let out = dir.path().join("qemu");
    let o = vmfs6(
        img,
        &[
            "vm",
            "convert",
            "/vm1",
            "--target",
            "qemu",
            "-q",
            "--to",
            out.to_str().unwrap(),
        ],
    );
    assert!(o.status.success(), "{}", text(&o));
    let script = std::fs::read_to_string(out.join("start-vm-one.sh")).unwrap();
    assert!(script.contains("$DIR/vm1.qcow2"), "{script}");
    assert!(script.contains("-device pvscsi"), "{script}");
    assert!(out.join("vm-one.vmx").exists());
    let q = std::fs::metadata(out.join("vm1.qcow2")).unwrap();
    assert!(q.len() < 16 << 20, "thin disk image should stay small");
    // A second run refuses to overwrite.
    let o = vmfs6(
        img,
        &[
            "vm",
            "convert",
            "/vm1",
            "--target",
            "qemu",
            "-q",
            "--to",
            out.to_str().unwrap(),
        ],
    );
    assert!(!o.status.success());
    assert!(text(&o).contains("--force"), "{}", text(&o));

    // convert for Proxmox, reusing the images.
    let o = vmfs6(
        img,
        &[
            "vm",
            "convert",
            "/vm1",
            "--target",
            "proxmox",
            "--vmid",
            "150",
            "--storage",
            "tank",
            "--no-extract",
            "--to",
            out.to_str().unwrap(),
        ],
    );
    assert!(o.status.success(), "{}", text(&o));
    let script = std::fs::read_to_string(out.join("proxmox-vm-one.sh")).unwrap();
    assert!(
        script.contains("VMID=150") && script.contains("STORAGE=tank"),
        "{script}"
    );
    assert!(
        script.contains("--scsi0 \"$STORAGE:0,import-from=$IMAGES/vm1.qcow2\""),
        "{script}"
    );
    assert!(script.contains("--bios ovmf"), "{script}");
    let canon = out.canonicalize().unwrap();
    assert!(
        script.contains(&format!("IMAGES={}", canon.display())),
        "{script}"
    );

    // Proxmox needs a VM ID.
    let o = vmfs6(
        img,
        &["vm", "convert", "/vm1", "--target", "proxmox", "--to", "x"],
    );
    assert!(!o.status.success());

    // A VM with a disk elsewhere: nothing is extracted, and the error says why.
    let out2 = dir.path().join("two");
    let o = vmfs6(
        img,
        &[
            "vm",
            "convert",
            "/vm-two",
            "--target",
            "qemu",
            "--to",
            out2.to_str().unwrap(),
        ],
    );
    assert!(!o.status.success());
    assert!(text(&o).contains("scsi0:1"), "{}", text(&o));
    assert!(!out2.exists());
}
