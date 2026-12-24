//! VMware `.vmx` configuration files, and turning them into Proxmox or
//! QEMU virtual machines.
//!
//! Only the settings needed to boot the VM elsewhere are read: name,
//! memory, CPUs, firmware, guest OS, disks and network cards. The output
//! is a shell script for the user to review and run, never a change made
//! directly to a hypervisor.

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// A parsed `.vmx` file: keys are lower-cased, values unquoted and decoded.
#[derive(Debug, Clone, Default)]
pub struct Vmx {
    entries: BTreeMap<String, String>,
}

/// Decode VMware's `|XX` escapes (e.g. `|22` for a double quote).
fn decode(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'|'
            && i + 2 < b.len()
            && let Ok(x) = u8::from_str_radix(&v[i + 1..i + 3], 16)
        {
            out.push(x);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Vmx {
    pub fn parse(text: &str) -> Vmx {
        let mut entries = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            let v = v.strip_prefix('"').unwrap_or(v);
            let v = v.strip_suffix('"').unwrap_or(v);
            entries.insert(k.trim().to_ascii_lowercase(), decode(v));
        }
        Vmx { entries }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .get(&key.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.get(key).map(|v| v.eq_ignore_ascii_case("true"))
    }

    fn num(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(|v| v.trim().parse().ok())
    }

    pub fn config(&self) -> VmConfig {
        let vcpus = self.num("numvcpus").unwrap_or(1).max(1);
        let cps = self
            .num("cpuid.corespersocket")
            .filter(|&c| c > 0 && vcpus.is_multiple_of(c))
            .unwrap_or(1);
        VmConfig {
            name: self.get("displayName").unwrap_or("vm").to_owned(),
            memory_mb: self.num("memSize"),
            vcpus,
            cores_per_socket: cps,
            guest_os: self.get("guestOS").unwrap_or("").to_owned(),
            efi: self
                .get("firmware")
                .is_some_and(|f| f.eq_ignore_ascii_case("efi")),
            secure_boot: self.flag("uefi.secureBoot.enabled").unwrap_or(false),
            disks: self.disks(),
            nics: self.nics(),
        }
    }

    fn disks(&self) -> Vec<VmDisk> {
        let mut out = Vec::new();
        for (k, file) in &self.entries {
            let Some(dev) = k.strip_suffix(".filename") else {
                continue;
            };
            let Some((ctrl, unit)) = dev.split_once(':') else {
                continue;
            };
            let Some(bus) = [Bus::Scsi, Bus::Sata, Bus::Nvme, Bus::Ide]
                .into_iter()
                .find(|b| ctrl.starts_with(b.vmx_prefix()))
            else {
                continue;
            };
            let (Ok(controller), Ok(unit)) = (
                ctrl[bus.vmx_prefix().len()..].parse::<u32>(),
                unit.parse::<u32>(),
            ) else {
                continue;
            };
            if self.flag(&format!("{dev}.present")) == Some(false)
                || self.flag(&format!("{ctrl}.present")) == Some(false)
            {
                continue;
            }
            let dtype = self
                .get(&format!("{dev}.deviceType"))
                .unwrap_or("")
                .to_ascii_lowercase();
            let lower = file.to_ascii_lowercase();
            if dtype.contains("cdrom") || !lower.ends_with(".vmdk") {
                continue;
            }
            out.push(VmDisk {
                bus,
                controller,
                unit,
                controller_model: self
                    .get(&format!("{ctrl}.virtualDev"))
                    .map(str::to_ascii_lowercase),
                file: file.clone(),
            });
        }
        out.sort_by_key(|d| (d.bus, d.controller, d.unit));
        out
    }

    fn nics(&self) -> Vec<VmNic> {
        let mut out = Vec::new();
        for i in 0..10 {
            let p = format!("ethernet{i}");
            if self.flag(&format!("{p}.present")) != Some(true) {
                continue;
            }
            let mac = if self
                .get(&format!("{p}.addressType"))
                .is_some_and(|t| t.eq_ignore_ascii_case("static"))
            {
                self.get(&format!("{p}.address"))
            } else {
                self.get(&format!("{p}.generatedAddress"))
            };
            out.push(VmNic {
                index: i,
                model: self
                    .get(&format!("{p}.virtualDev"))
                    .unwrap_or("e1000")
                    .to_ascii_lowercase(),
                mac: mac.map(str::to_ascii_lowercase),
            });
        }
        out
    }
}

/// Where a disk named in a .vmx lives on this datastore.
///
/// `fileName` is either relative to the .vmx folder or an ESXi path
/// `/vmfs/volumes/<datastore>/...`, where `<datastore>` is a label or UUID.
/// Returns `Err` with the datastore name when the disk is on another one.
pub fn disk_path(
    file: &str,
    vmx_dir: &str,
    label: &str,
    uuid: &str,
) -> std::result::Result<String, String> {
    let Some(rest) = file.strip_prefix("/vmfs/volumes/") else {
        return Ok(if file.starts_with('/') {
            file.to_owned()
        } else {
            format!("{}/{file}", vmx_dir.trim_end_matches('/'))
        });
    };
    let (ds, path) = rest.split_once('/').unwrap_or((rest, ""));
    if ds == label || ds.eq_ignore_ascii_case(uuid) {
        Ok(format!("/{path}"))
    } else {
        Err(ds.to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bus {
    Scsi,
    Sata,
    Nvme,
    Ide,
}

impl Bus {
    fn vmx_prefix(self) -> &'static str {
        match self {
            Bus::Scsi => "scsi",
            Bus::Sata => "sata",
            Bus::Nvme => "nvme",
            Bus::Ide => "ide",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VmDisk {
    pub bus: Bus,
    pub controller: u32,
    pub unit: u32,
    /// `scsiN.virtualDev`: pvscsi, lsilogic, lsisas1068, buslogic.
    pub controller_model: Option<String>,
    /// The `fileName` as written in the .vmx.
    pub file: String,
}

impl VmDisk {
    /// Where the disk sits in VMware terms, e.g. `scsi0:1`.
    pub fn slot(&self) -> String {
        format!("{}{}:{}", self.bus.vmx_prefix(), self.controller, self.unit)
    }
}

#[derive(Debug, Clone)]
pub struct VmNic {
    pub index: u32,
    /// vmxnet3, e1000, e1000e, vlance...
    pub model: String,
    pub mac: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub name: String,
    pub memory_mb: Option<u64>,
    pub vcpus: u64,
    pub cores_per_socket: u64,
    pub guest_os: String,
    pub efi: bool,
    pub secure_boot: bool,
    pub disks: Vec<VmDisk>,
    pub nics: Vec<VmNic>,
}

/// Default memory when the .vmx does not say.
const DEFAULT_MEMORY_MB: u64 = 2048;

impl VmConfig {
    pub fn memory(&self) -> u64 {
        self.memory_mb.unwrap_or(DEFAULT_MEMORY_MB)
    }

    pub fn sockets(&self) -> u64 {
        self.vcpus / self.cores_per_socket
    }

    pub fn is_windows(&self) -> bool {
        self.guest_os.to_ascii_lowercase().starts_with("win")
    }

    /// Proxmox `ostype` for the VMware `guestOS`.
    pub fn proxmox_ostype(&self) -> &'static str {
        let g = self.guest_os.to_ascii_lowercase();
        if g.starts_with("win") {
            if ["11", "2022", "2025", "srvnext"]
                .iter()
                .any(|v| g.contains(v))
            {
                "win11"
            } else if g.starts_with("windows8") {
                "win8"
            } else if g.starts_with("windows7") || g.contains("2008r2") {
                "win7"
            } else {
                "win10"
            }
        } else if [
            "linux", "ubuntu", "rhel", "centos", "debian", "sles", "suse", "oracle", "rocky",
            "alma", "fedora", "photon", "coreos", "asianux", "amazon",
        ]
        .iter()
        .any(|v| g.contains(v))
        {
            "l26"
        } else if g.contains("solaris") {
            "solaris"
        } else {
            "other"
        }
    }

    /// Name usable as a Proxmox VM name (a DNS label).
    pub fn safe_name(&self) -> String {
        let s: String = self
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let s = s.trim_matches('-');
        if s.is_empty() { "vm".into() } else { s.into() }
    }
}

/// Which emulated disk controller to give the converted VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetBus {
    /// Keep what the guest already has drivers for: PVSCSI stays PVSCSI,
    /// NVMe stays NVMe (QEMU only); everything else becomes SATA, which
    /// every current OS can boot from without extra drivers.
    Auto,
    Sata,
    /// virtio-scsi; the guest needs virtio drivers (Linux has them).
    VirtioScsi,
    /// virtio-blk; the guest needs virtio drivers (Linux has them).
    VirtioBlk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placed {
    Pvscsi,
    Nvme,
    Sata,
    VirtioScsi,
    VirtioBlk,
}

/// What `TargetBus` means for one disk. `nvme_ok` is false for Proxmox,
/// which has no NVMe disk bus.
fn place(disk: &VmDisk, bus: TargetBus, nvme_ok: bool) -> Placed {
    match bus {
        TargetBus::Sata => Placed::Sata,
        TargetBus::VirtioScsi => Placed::VirtioScsi,
        TargetBus::VirtioBlk => Placed::VirtioBlk,
        TargetBus::Auto => match disk.bus {
            Bus::Scsi if disk.controller_model.as_deref() == Some("pvscsi") => Placed::Pvscsi,
            Bus::Nvme if nvme_ok => Placed::Nvme,
            _ => Placed::Sata,
        },
    }
}

/// QEMU and Proxmox NIC model for a VMware one.
fn nic_model(model: &str) -> &'static str {
    match model {
        "vmxnet3" => "vmxnet3",
        "e1000e" => "e1000e",
        _ => "e1000",
    }
}

/// A disk once extracted: the .vmx entry and the image file for it.
#[derive(Debug, Clone)]
pub struct ConvertedDisk {
    pub disk: VmDisk,
    /// Image file name, relative to the script's folder.
    pub image: String,
    pub qcow2: bool,
}

fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=,".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

fn header(out: &mut String, cfg: &VmConfig, source: &str) {
    let _ = writeln!(out, "#!/bin/sh");
    let _ = writeln!(out, "# Generated by vmfs6 from {source}");
    let _ = writeln!(
        out,
        "# VM \"{}\": {} MiB, {} vCPU ({} socket(s) x {} core(s)), {} firmware, guestOS {}",
        cfg.name,
        cfg.memory(),
        cfg.vcpus,
        cfg.sockets(),
        cfg.cores_per_socket,
        if cfg.efi { "UEFI" } else { "BIOS" },
        if cfg.guest_os.is_empty() {
            "unknown"
        } else {
            &cfg.guest_os
        }
    );
    if cfg.memory_mb.is_none() {
        let _ = writeln!(
            out,
            "# memSize was not set in the .vmx; using {DEFAULT_MEMORY_MB} MiB."
        );
    }
    if cfg.secure_boot {
        let _ = writeln!(
            out,
            "# Secure Boot was on in VMware. It is off here; turn it on once the VM boots."
        );
    }
}

fn bus_notes(out: &mut String, disks: &[ConvertedDisk], placed: &[Placed]) {
    for (d, p) in disks.iter().zip(placed) {
        if *p == Placed::Sata
            && d.disk.bus == Bus::Scsi
            && d.disk.controller_model.as_deref() != Some("pvscsi")
        {
            let _ = writeln!(
                out,
                "# {} was on a {} controller, which QEMU does not emulate; attached as SATA.",
                d.disk.slot(),
                d.disk.controller_model.as_deref().unwrap_or("SCSI")
            );
        }
        if matches!(p, Placed::VirtioScsi | Placed::VirtioBlk) {
            let _ = writeln!(
                out,
                "# {} is attached as virtio: Windows guests need the virtio drivers installed first.",
                d.disk.slot()
            );
            break;
        }
    }
}

/// A script that starts the VM with `qemu-system-x86_64`. Disk images are
/// found next to the script. Set BRIDGE to use a bridge instead of user
/// networking, and OVMF_CODE / OVMF_VARS if the firmware lives elsewhere.
pub fn qemu_script(
    cfg: &VmConfig,
    disks: &[ConvertedDisk],
    bus: TargetBus,
    source: &str,
) -> String {
    let mut s = String::new();
    header(&mut s, cfg, source);
    let placed: Vec<Placed> = disks.iter().map(|d| place(&d.disk, bus, true)).collect();
    bus_notes(&mut s, disks, &placed);
    let name = cfg.safe_name();
    s += "set -e\nDIR=$(cd \"$(dirname \"$0\")\" && pwd)\n";
    if cfg.efi {
        // UEFI firmware paths differ by distribution (Debian/Ubuntu, Arch,
        // Fedora); OVMF_CODE and OVMF_VARS override the search.
        s += "if [ -z \"$OVMF_CODE\" ]; then\n\
              \x20 for d in /usr/share/OVMF:OVMF_CODE_4M.fd:OVMF_VARS_4M.fd \\\n\
              \x20          /usr/share/edk2/x64:OVMF_CODE.4m.fd:OVMF_VARS.4m.fd \\\n\
              \x20          /usr/share/edk2/ovmf:OVMF_CODE.fd:OVMF_VARS.fd \\\n\
              \x20          /usr/share/OVMF:OVMF_CODE.fd:OVMF_VARS.fd; do\n\
              \x20   p=${d%%:*}; r=${d#*:}\n\
              \x20   if [ -f \"$p/${r%%:*}\" ]; then OVMF_CODE=$p/${r%%:*}; OVMF_VARS=$p/${r#*:}; break; fi\n\
              \x20 done\n\
              fi\n\
              [ -n \"$OVMF_CODE\" ] || { echo \"UEFI firmware (OVMF) not found: install ovmf/edk2-ovmf or set OVMF_CODE and OVMF_VARS\" >&2; exit 1; }\n";
        let _ = writeln!(
            s,
            "VARS=\"$DIR/{name}_VARS.fd\"\n[ -f \"$VARS\" ] || cp \"$OVMF_VARS\" \"$VARS\""
        );
    }
    s += "\n# Networking: user-mode (NAT) by default; BRIDGE=br0 ./this-script for a bridge.\n";
    s += "# Arguments given to this script are passed on to QEMU.\n";
    // Prepended in reverse so the cards keep their order before "$@".
    for n in cfg.nics.iter().rev() {
        let mac = n
            .mac
            .as_deref()
            .map(|m| format!(",mac={m}"))
            .unwrap_or_default();
        let model = nic_model(&n.model);
        let _ = writeln!(
            s,
            "if [ -n \"$BRIDGE\" ]; then set -- -nic bridge,br=\"$BRIDGE\",model={model}{mac} \"$@\"; \
             else set -- -nic user,model={model}{mac} \"$@\"; fi"
        );
    }
    if cfg.nics.is_empty() {
        s += "set -- -nic none \"$@\"\n";
    }
    s += "\nexec qemu-system-x86_64 \\\n";
    let _ = writeln!(s, "  -name {} \\", sh_quote(&cfg.name));
    s += "  -machine q35,accel=kvm -cpu host \\\n";
    let _ = writeln!(
        s,
        "  -smp {},sockets={},cores={} -m {} \\",
        cfg.vcpus,
        cfg.sockets(),
        cfg.cores_per_socket,
        cfg.memory()
    );
    if cfg.efi {
        s += "  -drive if=pflash,format=raw,readonly=on,file=\"$OVMF_CODE\" \\\n";
        s += "  -drive if=pflash,format=raw,file=\"$VARS\" \\\n";
    }
    let mut pvscsi = false;
    let mut virtio_scsi = false;
    let mut sata_port = 0;
    for (i, (d, p)) in disks.iter().zip(&placed).enumerate() {
        let fmt = if d.qcow2 { "qcow2" } else { "raw" };
        let _ = writeln!(
            s,
            "  -drive file=\"$DIR/{}\",format={fmt},if=none,id=disk{i} \\",
            d.image
        );
        let boot = if i == 0 { ",bootindex=0" } else { "" };
        let dev = match p {
            Placed::Pvscsi => {
                if !pvscsi {
                    s += "  -device pvscsi,id=pvscsi0 \\\n";
                    pvscsi = true;
                }
                format!("scsi-hd,bus=pvscsi0.0,drive=disk{i}")
            }
            Placed::VirtioScsi => {
                if !virtio_scsi {
                    s += "  -device virtio-scsi-pci,id=vscsi0 \\\n";
                    virtio_scsi = true;
                }
                format!("scsi-hd,bus=vscsi0.0,drive=disk{i}")
            }
            Placed::VirtioBlk => format!("virtio-blk-pci,drive=disk{i}"),
            Placed::Nvme => format!("nvme,serial=disk{i},drive=disk{i}"),
            Placed::Sata => {
                // q35's built-in AHCI controller has six ports, ide.0 to ide.5.
                let port = sata_port;
                sata_port += 1;
                format!("ide-hd,bus=ide.{port},drive=disk{i}")
            }
        };
        let _ = writeln!(s, "  -device {dev}{boot} \\");
    }
    s += "  -device qemu-xhci -device usb-tablet \\\n";
    s += "  \"$@\"\n";
    s
}

/// Proxmox: create a new VM or add the disks to an existing one.
#[derive(Debug, Clone)]
pub struct ProxmoxTarget {
    pub vmid: u32,
    pub storage: String,
    pub bridge: String,
    /// Import the disks into an existing VM (as unused disks) instead of
    /// creating a VM.
    pub attach: bool,
}

/// A script of `qm` commands to run on the Proxmox host. `image_dir` is the
/// absolute folder holding the images, as seen from that host.
pub fn proxmox_script(
    cfg: &VmConfig,
    disks: &[ConvertedDisk],
    bus: TargetBus,
    target: &ProxmoxTarget,
    image_dir: &str,
    source: &str,
) -> String {
    let mut s = String::new();
    header(&mut s, cfg, source);
    let placed: Vec<Placed> = disks.iter().map(|d| place(&d.disk, bus, false)).collect();
    if !target.attach {
        bus_notes(&mut s, disks, &placed);
    }
    s += "set -e\n";
    let _ = writeln!(s, "VMID={}", target.vmid);
    let _ = writeln!(s, "STORAGE={}", sh_quote(&target.storage));
    let _ = writeln!(s, "IMAGES={}", sh_quote(image_dir));
    let img = |d: &ConvertedDisk| format!("\"$IMAGES\"/{}", sh_quote(&d.image));

    if target.attach {
        s += "\n# Import the disks into existing VM $VMID. They appear as unused disks:\n";
        s += "# attach them under Hardware in the web interface, then set the boot order.\n";
        s += "qm status \"$VMID\" >/dev/null\n";
        for d in disks {
            let _ = writeln!(s, "qm disk import \"$VMID\" {} \"$STORAGE\"", img(d));
        }
        return s;
    }

    let _ = writeln!(s, "BRIDGE={}", sh_quote(&target.bridge));
    s += "\nif qm status \"$VMID\" >/dev/null 2>&1; then\n  \
          echo \"VM $VMID already exists; pick another VMID\" >&2\n  exit 1\nfi\n\n";
    let scsihw = if placed.contains(&Placed::Pvscsi) {
        "pvscsi"
    } else {
        "virtio-scsi-single"
    };
    let mut create = format!(
        "qm create \"$VMID\" --name {} --memory {} --sockets {} --cores {} --ostype {} \\\n  \
         --machine q35 --scsihw {scsihw} --agent 0",
        sh_quote(&cfg.safe_name()),
        cfg.memory(),
        cfg.sockets(),
        cfg.cores_per_socket,
        cfg.proxmox_ostype(),
    );
    if cfg.efi {
        create += " --bios ovmf";
    }
    for (i, n) in cfg.nics.iter().enumerate() {
        let mac = n
            .mac
            .as_deref()
            .map(|m| format!(",macaddr={m}"))
            .unwrap_or_default();
        let _ = write!(
            create,
            " \\\n  --net{i} {},bridge=\"$BRIDGE\"{mac}",
            nic_model(&n.model)
        );
    }
    s += &create;
    s += "\n";
    if cfg.efi {
        s += "qm set \"$VMID\" --efidisk0 \"$STORAGE:1,efitype=4m,pre-enrolled-keys=0\"\n";
    }
    let mut next = BTreeMap::<&str, u32>::new();
    let mut boot = None;
    for (d, p) in disks.iter().zip(&placed) {
        let kind = match p {
            Placed::Pvscsi | Placed::VirtioScsi => "scsi",
            Placed::VirtioBlk => "virtio",
            Placed::Sata | Placed::Nvme => "sata",
        };
        let n = next.entry(kind).or_insert(0);
        let slot = format!("{kind}{n}");
        *n += 1;
        let _ = writeln!(
            s,
            "qm set \"$VMID\" --{slot} \"$STORAGE:0,import-from=$IMAGES/{}\"",
            d.image
        );
        boot.get_or_insert(slot);
    }
    if let Some(b) = boot {
        let _ = writeln!(s, "qm set \"$VMID\" --boot order={b}");
    }
    s += "echo \"Created VM $VMID. Check its hardware, then start it with: qm start $VMID\"\n";
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const VMX: &str = r#".encoding = "UTF-8"
config.version = "8"
displayName = "web server |22prod|22"
memSize = "8192"
numvcpus = "4"
cpuid.coresPerSocket = "2"
firmware = "efi"
uefi.secureBoot.enabled = "TRUE"
guestOS = "ubuntu-64"
scsi0.present = "TRUE"
scsi0.virtualDev = "pvscsi"
scsi0:0.present = "TRUE"
scsi0:0.fileName = "web.vmdk"
scsi0:1.present = "TRUE"
scsi0:1.fileName = "/vmfs/volumes/ds2/web/web_1.vmdk"
scsi1.present = "TRUE"
scsi1.virtualDev = "lsisas1068"
scsi1:0.present = "TRUE"
scsi1:0.fileName = "data.vmdk"
sata0.present = "TRUE"
sata0:0.present = "TRUE"
sata0:0.deviceType = "cdrom-image"
sata0:0.fileName = "/vmfs/volumes/iso/ubuntu.iso"
nvme0:0.present = "FALSE"
nvme0:0.fileName = "old.vmdk"
ethernet0.present = "TRUE"
ethernet0.virtualDev = "vmxnet3"
ethernet0.addressType = "generated"
ethernet0.generatedAddress = "00:0C:29:AA:BB:CC"
ethernet1.present = "TRUE"
ethernet1.addressType = "static"
ethernet1.address = "00:50:56:11:22:33"
"#;

    fn converted(cfg: &VmConfig) -> Vec<ConvertedDisk> {
        cfg.disks
            .iter()
            .enumerate()
            .map(|(i, d)| ConvertedDisk {
                disk: d.clone(),
                image: format!("disk{i}.qcow2"),
                qcow2: true,
            })
            .collect()
    }

    #[test]
    fn parses_vmx() {
        let cfg = Vmx::parse(VMX).config();
        assert_eq!(cfg.name, "web server \"prod\"");
        assert_eq!(cfg.safe_name(), "web-server--prod");
        assert_eq!((cfg.memory(), cfg.vcpus, cfg.sockets()), (8192, 4, 2));
        assert!(cfg.efi && cfg.secure_boot);
        assert_eq!(cfg.proxmox_ostype(), "l26");
        let slots: Vec<String> = cfg.disks.iter().map(VmDisk::slot).collect();
        // The CD-ROM and the disabled NVMe disk are left out.
        assert_eq!(slots, ["scsi0:0", "scsi0:1", "scsi1:0"]);
        assert_eq!(cfg.disks[2].controller_model.as_deref(), Some("lsisas1068"));
        assert_eq!(cfg.nics.len(), 2);
        assert_eq!(cfg.nics[0].mac.as_deref(), Some("00:0c:29:aa:bb:cc"));
        assert_eq!(cfg.nics[1].mac.as_deref(), Some("00:50:56:11:22:33"));
        assert_eq!(cfg.nics[1].model, "e1000");
    }

    #[test]
    fn disk_paths() {
        let p = |f| disk_path(f, "/web", "ds1", "5f1e-aa");
        assert_eq!(p("web.vmdk"), Ok("/web/web.vmdk".into()));
        assert_eq!(
            p("/vmfs/volumes/ds1/web/web.vmdk"),
            Ok("/web/web.vmdk".into())
        );
        assert_eq!(p("/vmfs/volumes/5F1E-AA/x/y.vmdk"), Ok("/x/y.vmdk".into()));
        assert_eq!(p("/vmfs/volumes/ds2/web/web_1.vmdk"), Err("ds2".into()));
    }

    #[test]
    fn os_types() {
        let os = |g: &str| {
            Vmx::parse(&format!("guestOS = \"{g}\""))
                .config()
                .proxmox_ostype()
        };
        assert_eq!(os("windows2019srv-64"), "win10");
        assert_eq!(os("windows2022srvNext-64"), "win11");
        assert_eq!(os("windows11-64"), "win11");
        assert_eq!(os("windows7-64"), "win7");
        assert_eq!(os("rhel9-64"), "l26");
        assert_eq!(os("freebsd13-64"), "other");
    }

    #[test]
    fn qemu_keeps_pvscsi_and_moves_lsi_to_sata() {
        let cfg = Vmx::parse(VMX).config();
        let s = qemu_script(&cfg, &converted(&cfg), TargetBus::Auto, "/web/web.vmx");
        assert!(s.contains("-device pvscsi,id=pvscsi0"), "{s}");
        assert!(
            s.contains("scsi-hd,bus=pvscsi0.0,drive=disk0,bootindex=0"),
            "{s}"
        );
        assert!(s.contains("ide-hd,bus=ide.0,drive=disk2"), "{s}");
        assert!(s.contains("lsisas1068 controller"), "{s}");
        assert!(s.contains("OVMF_CODE"), "{s}");
        assert!(s.contains("model=vmxnet3,mac=00:0c:29:aa:bb:cc"), "{s}");
        assert!(s.contains("-smp 4,sockets=2,cores=2 -m 8192"), "{s}");
        assert!(s.contains("-name 'web server \"prod\"'"), "{s}");
    }

    #[test]
    fn proxmox_create_and_attach() {
        let cfg = Vmx::parse(VMX).config();
        let disks = converted(&cfg);
        let mut t = ProxmoxTarget {
            vmid: 120,
            storage: "local-lvm".into(),
            bridge: "vmbr0".into(),
            attach: false,
        };
        let s = proxmox_script(
            &cfg,
            &disks,
            TargetBus::Auto,
            &t,
            "/srv/img",
            "/web/web.vmx",
        );
        assert!(
            s.contains("qm create \"$VMID\" --name web-server--prod --memory 8192"),
            "{s}"
        );
        assert!(s.contains("--ostype l26"), "{s}");
        assert!(s.contains("--scsihw pvscsi"), "{s}");
        assert!(s.contains("--bios ovmf"), "{s}");
        assert!(s.contains("--efidisk0"), "{s}");
        assert!(
            s.contains("--net0 vmxnet3,bridge=\"$BRIDGE\",macaddr=00:0c:29:aa:bb:cc"),
            "{s}"
        );
        assert!(
            s.contains("--scsi0 \"$STORAGE:0,import-from=$IMAGES/disk0.qcow2\""),
            "{s}"
        );
        assert!(
            s.contains("--scsi1 \"$STORAGE:0,import-from=$IMAGES/disk1.qcow2\""),
            "{s}"
        );
        assert!(
            s.contains("--sata0 \"$STORAGE:0,import-from=$IMAGES/disk2.qcow2\""),
            "{s}"
        );
        assert!(s.contains("--boot order=scsi0"), "{s}");

        t.attach = true;
        let s = proxmox_script(
            &cfg,
            &disks,
            TargetBus::Auto,
            &t,
            "/srv/img",
            "/web/web.vmx",
        );
        assert!(!s.contains("qm create"), "{s}");
        assert_eq!(s.matches("qm disk import \"$VMID\"").count(), 3, "{s}");
    }

    #[test]
    fn virtio_override() {
        let cfg = Vmx::parse(VMX).config();
        let disks = converted(&cfg);
        let s = qemu_script(&cfg, &disks, TargetBus::VirtioBlk, "x");
        assert_eq!(s.matches("virtio-blk-pci").count(), 3, "{s}");
        let t = ProxmoxTarget {
            vmid: 1,
            storage: "s".into(),
            bridge: "b".into(),
            attach: false,
        };
        let s = proxmox_script(&cfg, &disks, TargetBus::VirtioScsi, &t, "/i", "x");
        assert!(s.contains("--scsihw virtio-scsi-single"), "{s}");
        assert!(s.contains("--scsi2 "), "{s}");
    }
}
