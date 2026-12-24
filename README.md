# vmfs6 (Rust)

Read-only access to VMware **VMFS6** datastores from Linux, with direct
extraction of virtual disks to **qcow2** or raw images.

This is a Rust rewrite of the C `vmfs6-tools` and
replaces it for reading, extracting and mounting. It is a standalone Cargo
project and does not depend on the C code. It fixes the crashes and silent data corruption the C tools
showed on large datastores and disks (see [Fixed C bugs](#fixed-c-bugs)).

## Build

```bash
cargo build --release
```

The binary is `target/release/vmfs6`.

### Debian package

A prebuilt package is in `dist/`. Rebuild it with:

```bash
packaging/build-deb.sh
```

This builds a static (musl) binary, which needs the
`x86_64-unknown-linux-musl` Rust target, and assembles the `.deb` with `ar` and
`tar` (no `dpkg-deb` needed). The package installs only `/usr/bin/vmfs6` and
runs on any x86-64 Debian or Ubuntu release. 

### Continuous integration

`.github/workflows/ci.yml` runs on every push and pull request:

1. `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test`, with
   `qemu-utils` and `fuse3` installed so the qcow2 and mount checks run.
2. Builds the `.deb` for amd64 and arm64, installs and removes it on the runner
   as a smoke test, and uploads it as a workflow artifact.
3. On a `v*` tag (e.g. `v0.1.0`), attaches both `.deb` files to a GitHub
   release.

Set the repository variables `DEBFULLNAME` and `DEBEMAIL` to choose the
package's Maintainer field. The workflow expects this folder to be the
repository root; if it is a subfolder, move the file to the repository's
`.github/workflows/` and uncomment its `defaults:` block.

## Usage

For a step-by-step guide (finding the datastore, moving a VM to KVM,
troubleshooting), see [docs/USAGE.md](docs/USAGE.md).

Every command takes the datastore with `-d`. That can be a VMFS partition
(`/dev/sdb1`), a whole disk or disk image with an MBR or GPT partition table
(`/dev/sdb`, `disk.img`), or an image of the partition. For datastores that
span several devices, pass `-d` once per extent.

```bash
vmfs6 -d /dev/sdb info                  # volume, filesystem and resource-file details
vmfs6 -d /dev/sdb df                    # capacity and usage
vmfs6 -d /dev/sdb ls -l /               # list a directory (-a: dotfiles, -R: recurse)
vmfs6 -d /dev/sdb stat /myvm/myvm-flat.vmdk
vmfs6 -d /dev/sdb cat /myvm/myvm.vmx    # file contents to stdout
vmfs6 -d /dev/sdb map /myvm/myvm-flat.vmdk   # on-disk layout (holes / volume offsets)
vmfs6 -d /dev/sdb mount /mnt/datastore  # read-only FUSE mount (see below)
vmfs6 -d /dev/sdb browse                # full-screen file explorer (? for keys)
vmfs6 -d /dev/sdb vm show /myvm         # a VM's settings and disks, from its .vmx
vmfs6 -d /dev/sdb vm convert /myvm --target proxmox --vmid 120 --to DIR
                                        # extract the disks + write a qm script
```

### Mounting

```bash
mkdir -p /mnt/datastore
vmfs6 -d /dev/sdb mount /mnt/datastore      # runs in the foreground until unmounted
fusermount3 -u /mnt/datastore               # from another terminal
```

The mount is read-only and needs no libfuse development package, only
`/dev/fuse` and `fusermount3`. If `vmfs6` is killed, the mount is removed
automatically. By default only the user who mounted it can access it. Pass
`--allow-other` to let other users and root in; non-root users then need
`user_allow_other` in `/etc/fuse.conf`. Files show the owners and modes stored
on VMFS (usually root). RDM files list normally, but reading them returns an
I/O error because their data is on another LUN.

### Extracting virtual disks

```bash
# Give the descriptor (.vmdk) — its -flat.vmdk extent is found automatically.
vmfs6 -d /dev/sdb extract /myvm/myvm.vmdk -o myvm.qcow2

# Raw (sparse) output, chosen by extension or --format raw
vmfs6 -d /dev/sdb extract /myvm/myvm.vmdk -o myvm.raw

# Stream raw data elsewhere
vmfs6 -d /dev/sdb extract /myvm/myvm.vmdk -o - | ssh host 'dd of=/dev/vg/disk bs=4M'

# Multi-extent datastore
vmfs6 -d /dev/sdb1 -d /dev/sdc1 extract /bigvm/bigvm.vmdk -o bigvm.qcow2
```

* The output format comes from `--format`, or the extension (`.raw`, `.img`,
  `.bin`, `.dd` mean raw); anything else is qcow2.
* Unallocated regions of thin disks are skipped without being read, so a
  mostly empty 2 TB thin disk extracts in seconds into a small file. All-zero
  data is also left out of the output (qcow2 unallocated clusters / sparse raw).
* qcow2 output is streamed and needs only a few MB of memory whatever the disk
  size. `--cluster-size` (default 64K, up to 2M) controls qcow2 granularity.
* Output goes to `<name>.partial` and is renamed only when complete. An
  existing output is never overwritten without `--force`.
* `--no-follow-descriptor` extracts the given file byte for byte.
* If a descriptor claims more sectors than its flat file holds, the disk is
  truncated or damaged and extraction stops with an error listing what is
  missing. `--allow-short-extents` extracts it anyway, writing the missing
  part as zeros and printing a warning (even with `-q`).
* If a flat file holds more data than its descriptor uses, the disk is
  extracted at the size the descriptor gives (what the VM sees), with a
  warning that the rest of the file is left out.

Not supported (the tool says so instead of producing a bad image):

* Snapshot/delta disks (`-000001.vmdk`, SESPARSE/VMFSSPARSE). Consolidate
  the snapshots first, or extract the base disk.
* RDM disks: their data lives on another LUN.

Check an extracted image with `qemu-img check myvm.qcow2`.

## Library

The crate is also a library (`vmfs6::Filesystem`, `vmfs6::export`) for
programs that need to read VMFS6.

## Tests

```bash
cargo test
```

The tests build synthetic VMFS6 images as sparse files, so they cost almost
no disk space. The images cover every block addressing mode (inline,
sub-block, direct, pointer, double-indirect, PB2, large file blocks), a 3 TiB
thin disk, resource-file offsets beyond 4 GiB, holes and to-be-zeroed blocks,
multi-page directories, symlinks, raw/MBR/GPT layouts and multi-extent
volumes. The FUSE test mounts the image when `/dev/fuse` and `fusermount3` are
available and is skipped otherwise. Exports are verified with an independent qcow2 reader and, if it is
installed, with `qemu-img check` and `qemu-img compare`. To write the test
image for use with other tools:

```bash
VMFS6_TEST_IMAGE_DIR=/tmp/vmfs6-img cargo test --test read -- --ignored write_test_image
```

The original C `debugvmfs6` reads this image the same way, apart from the
C bugs listed below.

## Fixed C bugs

These problems in the C implementation affect large datastores and disks.
Rows marked ✔ were reproduced by running the C `debugvmfs6` on the test
image; the rest were found by reading the code.

| C behaviour | Effect |
|---|---|
| ✔ Resource-file offsets (`area * area_size`) computed in 32 bits | Wrong data, or garbage pointers leading to crashes, once `.sbc.sf`/`.fdc.sf` grow past 4 GiB on large datastores |
| ✔ Inode block list copied only up to the first zero entry | Silent zeros for all data after the first hole in a thin file |
| Double-indirect lookup returns `EINVAL` on an empty primary pointer and follows empty secondary pointers | Reads of large sparse thin disks fail or return wrong data |
| Inline file data copied with unchecked length | Buffer overflow (crash) |
| Bitmap entry bitmaps copied with unchecked length into a 496-byte buffer | Stack overflow (crash) |
| Directory page-map and entry offsets not bounds-checked | Heap over-read (crash) on some directories |
| ✔ Unallocated range sized by the filesystem block size instead of the file's | Data skipped in sub-block files with holes |
| I/O crossing an extent boundary rejected | Read errors on multi-extent datastores |
| GPT not recognised | Whole-disk devices/images over 2 TB (always GPT) cannot be opened |
| ✔ `printf("VMFS version: ...")` on stdout | `debugvmfs6 cat file > disk.img` writes 16 bytes of text in front of the image |
| FUSE `read`/`readdir` use stack arrays sized by the kernel request | Stack exhaustion with large read sizes |

## Limitations

* Read-only. The C tools' experimental write support has not been ported.
* VMFS6 only (the C `vmfs-tools` handles VMFS3/5).
* The on-disk format is reverse-engineered. Large-file-block (512 MiB)
  addressing follows the C implementation, which was tested against real
  datastores but not against every ESXi version. Run `qemu-img check` on
  extracted images, and report problems with `vmfs6 info` and `vmfs6 map`
  output.
