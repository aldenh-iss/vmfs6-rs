# vmfs6 quick start

Common tasks with `vmfs6`. For every option, see the
[README](../README.md#usage) or `vmfs6 <command> --help`.

`vmfs6` never writes to the datastore. It is safe to run on a disk pulled
from an ESXi host, or on an image of one.

## 1. Find the datastore

Plug the disk in (or attach the image) and look for the VMFS partition:

```bash
lsblk -o NAME,SIZE,FSTYPE,LABEL
```

VMFS partitions show `VMFS_volume_member` as FSTYPE. You can give `vmfs6`
the partition (`/dev/sdb3`), the whole disk (`/dev/sdb`, which it searches
for the VMFS partition), or an image file (`disk.img`).

Reading a block device needs root, or membership of the `disk` group:

```bash
sudo vmfs6 -d /dev/sdb info
```

If `info` shows the filesystem label and block size, the datastore opened
correctly.

## 2. Look around

```bash
vmfs6 -d /dev/sdb df            # how full it is
vmfs6 -d /dev/sdb ls -l /       # one folder per VM, usually
vmfs6 -d /dev/sdb ls -l /myvm
```

```
-rw-r--r--   1     0     0             186 2024-03-02 10:41:07 myvm.vmdk
-rw-r--r--   1     0     0   3298534883328 2024-03-02 10:41:07 myvm-flat.vmdk
-rw-r--r--   1     0     0            3012 2024-03-02 10:41:07 myvm.vmx
```

A VM's disk is two files: a small text **descriptor** (`myvm.vmdk`) and the
data itself (`myvm-flat.vmdk`). Always pass the descriptor to `extract`.

The quickest way to look around is the file explorer:

```bash
vmfs6 -d /dev/sdb browse
```

Arrow keys move, Enter opens a folder or views a text file, `x` extracts the
selected file or disk, `?` lists the keys, `q` quits. The right pane shows
what the selected entry is: for a `.vmdk`, which flat file holds its data;
for a `.vmx`, the VM's memory, CPUs and disks.

Pressing `x` opens an extract dialog. Tab moves between its fields:

- **Folder**: type a path (`~` works), or Tab to **Places** and pick your
  home folder, the current folder, or any mounted filesystem with its free
  space. A folder that does not exist is created after you confirm.
- **Name**: the file name without extension.
- **Format**: ←→ to choose. Disks: `qcow2`, `raw` (`.raw`) or `raw .img`.
  Other files: `as is` (unchanged, own name), `raw` or `qcow2`. The
  extension follows the format.

The dialog shows the full output path before you press Enter, and remembers
the folder and format for the next extraction.

To browse the datastore with normal tools instead, mount it:

```bash
mkdir -p /mnt/ds
vmfs6 -d /dev/sdb mount /mnt/ds     # stays in the foreground
# in another terminal:
ls /mnt/ds; cp /mnt/ds/myvm/myvm.vmx ~/
fusermount3 -u /mnt/ds
```

## 3. Copy a single file out

```bash
vmfs6 -d /dev/sdb cat /myvm/myvm.vmx > myvm.vmx
```

`cat` suits small files such as `.vmx` and logs. For disks, use `extract`,
which skips unallocated space.

## 4. Move a VM to Proxmox or QEMU

Check what the VM has, and that each disk can be extracted:

```bash
vmfs6 -d /dev/sdb vm show /myvm
```

Then convert it. This extracts every disk listed in the `.vmx` and writes a
script that recreates the VM, with the same memory, CPUs, firmware (BIOS or
UEFI), network cards and MAC addresses:

```bash
# Proxmox: a script of qm commands that creates VM 120
vmfs6 -d /dev/sdb vm convert /myvm --target proxmox --vmid 120 --storage local-lvm --to /var/tmp/myvm

# Proxmox: add the disks to existing VM 120 instead (as unused disks)
vmfs6 -d /dev/sdb vm convert /myvm --target proxmox --vmid 120 --attach --to /var/tmp/myvm

# Plain QEMU/KVM: a start script next to the images
vmfs6 -d /dev/sdb vm convert /myvm --target qemu --to ~/vms/myvm
```

Nothing is changed on the hypervisor until you run the script, so read it
first (`proxmox-<name>.sh` or `start-<name>.sh` in the `--to` folder). Run
the Proxmox one on the Proxmox host as root. If the images are written to a
share that the host mounts somewhere else, give that path with `--host-dir`.

**Disk controllers.** By default, disks on VMware's PVSCSI controller stay
on PVSCSI, and other disks (LSI Logic, SATA, IDE) move to SATA, which any
current OS boots from without extra drivers. `--bus virtio-scsi` or
`--bus virtio-blk` is faster, but Windows guests need the virtio drivers
installed first.

The QEMU script uses NAT networking. Run it as `BRIDGE=br0 ./start-myvm.sh`
to use a bridge, and add any extra QEMU options after the script's name.

To extract a single disk instead, pass its descriptor, the `-flat.vmdk` or
the VM's folder:

```bash
vmfs6 -d /dev/sdb extract /myvm/myvm.vmdk -o myvm.qcow2
```

```
/myvm/myvm.vmdk: VMDK descriptor, extracting:
  /myvm/myvm-flat.vmdk (3.0 TiB)
Extracting /myvm/myvm.vmdk (3.0 TiB) to myvm.qcow2 as qcow2
Done: 3.0 TiB virtual, 4.0 MiB allocated data read, 3.0 TiB unallocated skipped, output 4.4 MiB
```

Thin disks only cost as much as their used data, in both time and space.
Check the result with `qemu-img check myvm.qcow2`.

If the descriptor names a flat file that is not there, as happens after a
VM was renamed or copied, `vmfs6` looks for the right one next to it and
prints a `note:` saying which file it used. Check the note before you rely
on the disk.

To write straight to a block device or another host, use raw output on
stdout:

```bash
vmfs6 -d /dev/sdb extract /myvm/myvm.vmdk -o - | ssh kvmhost 'dd of=/dev/vg0/myvm bs=4M'
```

## 5. Datastores on several disks

A datastore extended across several devices needs every extent, each with
its own `-d`, in any order:

```bash
vmfs6 -d /dev/sdb1 -d /dev/sdc1 ls /
```

## Troubleshooting

| Message | What to do |
|---|---|
| `cannot open datastore: ... Permission denied` | Run with `sudo`, or add yourself to the `disk` group. |
| `cannot open datastore: ...: no VMFS volume found` | Wrong device, or not VMFS6. VMFS3/5 datastores need the older `vmfs-tools`. |
| `volume has 2 extent(s) but 1 were given` | Pass every extent with `-d`. `--allow-missing-extents` opens the volume anyway, but files on the missing extent can't be read. |
| `... is not part of the same VMFS volume as ...` | One `-d` belongs to a different datastore. Check each device with `vmfs6 -d DEV info`. |
| `... is on datastore X; give that datastore's devices with -d too` | The VM has a disk on another datastore. Add that datastore's devices with more `-d` options, or extract that disk separately. |
| `several .vmx files` / `several disks; choose one` | Name the file instead of the folder. |
| `UEFI firmware (OVMF) not found` (QEMU script) | Install your distribution's `ovmf` or `edk2-ovmf` package, or set `OVMF_CODE` and `OVMF_VARS`. |
| `... is a SESPARSE snapshot/delta disk` | The VM has snapshots. Consolidate them in ESXi first, or extract the base disk (the descriptor without `-000001`). |
| `raw device mapping (RDM) files have no data on the datastore` | The disk's data is on a separate LUN. Read that LUN directly. |
| `... already exists (use --force to overwrite)` | Choose another output name, or add `--force`. |
| Extraction stops, reporting missing sectors | The flat file is shorter than its descriptor says (a truncated or damaged disk). `--allow-short-extents` extracts it anyway, with zeros for the missing part. |

When reporting a problem, include the output of `vmfs6 info` and, for a
specific file, `vmfs6 stat` and `vmfs6 map` on it.
