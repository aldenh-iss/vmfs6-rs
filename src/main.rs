use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use vmfs6::display::{fmt_time, mode_string};
use vmfs6::export::{self, DiskSource, ExportOptions, Format, human};
use vmfs6::fs::Run;
use vmfs6::inode::{FileType, Inode};
use vmfs6::vmx::{self, ConvertedDisk, ProxmoxTarget, TargetBus, Vmx};
use vmfs6::{Filesystem, format_uuid};

/// Read-only access to VMware VMFS6 datastores.
///
/// DEVICE may be a VMFS partition (e.g. /dev/sdb1), a whole disk or disk
/// image with an MBR or GPT partition table, or an image of the partition.
/// Pass -d once per extent for datastores spanning several devices.
#[derive(Parser)]
#[command(version, about, long_about)]
struct Cli {
    /// Device, partition or image holding the datastore (repeat for each extent).
    #[arg(short, long = "device", value_name = "DEVICE", global = true)]
    devices: Vec<PathBuf>,

    /// Open the volume even if some extents were not given.
    #[arg(long, global = true)]
    allow_missing_extents: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show volume and filesystem information.
    Info,
    /// Show block and file-descriptor usage.
    Df,
    /// List a directory.
    Ls {
        #[arg(default_value = "/")]
        path: String,
        /// Long listing.
        #[arg(short)]
        long: bool,
        /// Include entries starting with '.'.
        #[arg(short)]
        all: bool,
        /// Recurse into subdirectories.
        #[arg(short = 'R')]
        recursive: bool,
    },
    /// Show a file's inode.
    Stat { path: String },
    /// Write a file's contents to stdout.
    Cat { path: String },
    /// Show how a file's data is laid out on the volume.
    Map { path: String },
    /// Mount the datastore read-only with FUSE (runs until unmounted).
    ///
    /// Unmount with `fusermount3 -u MOUNTPOINT`. If the process is killed the
    /// mount is removed automatically.
    Mount {
        mountpoint: PathBuf,
        /// Allow other users (and root) to access the mount. Non-root users
        /// need `user_allow_other` in /etc/fuse.conf.
        #[arg(long)]
        allow_other: bool,
        /// Worker threads serving requests.
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Extract a virtual disk or file to a raw or qcow2 image.
    ///
    /// Given a VMDK descriptor (e.g. "/vm/vm.vmdk") its flat extent is
    /// extracted. Unallocated regions are skipped, so thin disks are fast
    /// and produce sparse output.
    Extract {
        /// File on the datastore, e.g. /myvm/myvm.vmdk
        path: String,
        /// Output file ("-" writes raw data to stdout).
        #[arg(short, long)]
        output: PathBuf,
        /// Output format (default: from the output file extension, else qcow2).
        #[arg(short, long, value_enum)]
        format: Option<OutFormat>,
        /// qcow2 cluster size (512 to 2M, power of two).
        #[arg(long, default_value = "64K", value_parser = parse_size)]
        cluster_size: u64,
        /// Extract PATH as-is even if it is a VMDK descriptor.
        #[arg(long)]
        no_follow_descriptor: bool,
        /// Extract even if the descriptor claims more sectors than the flat
        /// file holds, writing the missing part as zeros (the disk is
        /// truncated or damaged; without this flag extraction refuses).
        #[arg(long)]
        allow_short_extents: bool,
        /// Overwrite the output file if it exists.
        #[arg(long)]
        force: bool,
        /// No progress output.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Explore the datastore in a full-screen file browser.
    ///
    /// Browse folders, read .vmx files and logs, see which flat file each
    /// disk uses, and extract files or disks. Press ? inside for the keys.
    #[cfg(feature = "tui")]
    Browse {
        /// Folder (or file) to start at.
        #[arg(default_value = "/")]
        path: String,
    },
    /// Work with a virtual machine's .vmx: show it, or convert the VM to
    /// run on Proxmox or plain QEMU.
    #[command(subcommand)]
    Vm(VmCmd),
}

#[derive(Subcommand)]
enum VmCmd {
    /// Show a VM's settings and disks, and whether each disk can be
    /// extracted.
    Show {
        /// The .vmx file, or the VM's folder.
        vmx: String,
    },
    /// Extract a VM's disks and write a script that creates the VM.
    ///
    /// The script is for you to review and run: `--target proxmox` writes
    /// `qm` commands for the Proxmox host, `--target qemu` a script that
    /// starts the VM with qemu-system-x86_64. Nothing is changed on any
    /// hypervisor by this command.
    Convert {
        /// The .vmx file, or the VM's folder.
        vmx: String,
        /// Folder for the disk images and the script (created if needed).
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        #[arg(long, value_enum)]
        target: VmTarget,
        /// Proxmox: VM ID to create, or to attach the disks to with --attach.
        #[arg(long, required_if_eq("target", "proxmox"))]
        vmid: Option<u32>,
        /// Proxmox: storage for the imported disks.
        #[arg(long, default_value = "local-lvm")]
        storage: String,
        /// Proxmox: import the disks into the existing VM --vmid (as unused
        /// disks) instead of creating a VM.
        #[arg(long)]
        attach: bool,
        /// Proxmox: bridge for the network cards.
        #[arg(long, default_value = "vmbr0")]
        bridge: String,
        /// Folder the images will be in on the Proxmox host, if not --to
        /// (for example when --to is a network share mounted elsewhere).
        #[arg(long, value_name = "DIR")]
        host_dir: Option<String>,
        /// Disk controller for the new VM. `auto` keeps PVSCSI (and NVMe on
        /// QEMU), which the guest already has drivers for, and uses SATA for
        /// the rest. The virtio options need virtio drivers in the guest.
        #[arg(long, value_enum, default_value = "auto")]
        bus: BusArg,
        /// Image format.
        #[arg(short, long, value_enum, default_value = "qcow2")]
        format: OutFormat,
        /// Only write the script; the images are already there.
        #[arg(long)]
        no_extract: bool,
        /// Extract disks whose flat file is shorter than the descriptor
        /// claims, writing the missing part as zeros.
        #[arg(long)]
        allow_short_extents: bool,
        /// Overwrite existing images and script.
        #[arg(long)]
        force: bool,
        /// No progress output.
        #[arg(short, long)]
        quiet: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum VmTarget {
    Proxmox,
    Qemu,
}

#[derive(Clone, Copy, ValueEnum)]
enum BusArg {
    Auto,
    Sata,
    VirtioScsi,
    VirtioBlk,
}

#[derive(Clone, Copy, ValueEnum)]
enum OutFormat {
    Raw,
    Qcow2,
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().last() {
        Some((i, 'k' | 'K')) => (&s[..i], 1 << 10),
        Some((i, 'm' | 'M')) => (&s[..i], 1 << 20),
        _ => (s, 1),
    };
    let n: u64 = num.parse().map_err(|_| format!("invalid size: {s}"))?;
    let v = n * mult;
    if !v.is_power_of_two() || !(512..=2 << 20).contains(&v) {
        return Err("cluster size must be a power of two between 512 and 2M".into());
    }
    Ok(v)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if let Some(io) = e.downcast_ref::<io::Error>()
                && io.kind() == io::ErrorKind::BrokenPipe
            {
                return ExitCode::SUCCESS;
            }
            eprintln!("vmfs6: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    if cli.devices.is_empty() {
        bail!("no datastore given: use -d DEVICE (once per extent)");
    }
    let fs = Filesystem::open(&cli.devices, cli.allow_missing_extents)
        .context("cannot open datastore")?;
    match cli.cmd {
        Cmd::Info => info(&fs),
        Cmd::Df => {
            let u = fs.usage()?;
            let used = u.total_blocks - u.free_blocks;
            println!("Block size:  {}", human(u.block_size));
            println!(
                "Blocks:      {} total, {} used, {} free",
                u.total_blocks, used, u.free_blocks
            );
            println!(
                "Capacity:    {} total, {} used, {} free",
                human(u.total_blocks * u.block_size),
                human(used * u.block_size),
                human(u.free_blocks * u.block_size)
            );
            println!(
                "Inodes:      {} total, {} used, {} free",
                u.total_inodes,
                u.total_inodes - u.free_inodes,
                u.free_inodes
            );
            Ok(())
        }
        Cmd::Ls {
            path,
            long,
            all,
            recursive,
        } => ls(&fs, &path, long, all, recursive),
        Cmd::Stat { path } => {
            let i = fs.lookup(&path, false)?;
            print_stat(&path, &i);
            Ok(())
        }
        Cmd::Cat { path } => cat(&fs, &path),
        Cmd::Map { path } => map(&fs, &path),
        Cmd::Mount {
            mountpoint,
            allow_other,
            threads,
        } => {
            if !mountpoint.is_dir() {
                bail!("mount point {} is not a directory", mountpoint.display());
            }
            let opts = vmfs6::mount::MountOptions {
                allow_other,
                threads,
            };
            eprintln!(
                "Mounting {} read-only on {} (unmount with: fusermount3 -u {})",
                fs.info.label,
                mountpoint.display(),
                mountpoint.display()
            );
            vmfs6::mount::run(fs, &mountpoint, &opts)
                .with_context(|| format!("FUSE mount on {} failed", mountpoint.display()))
        }
        #[cfg(feature = "tui")]
        Cmd::Browse { path } => {
            if !io::stdout().is_terminal() {
                bail!("browse needs a terminal");
            }
            Ok(vmfs6::tui::run(&fs, &path)?)
        }
        Cmd::Vm(VmCmd::Show { vmx }) => vm_show(&fs, &vmx),
        Cmd::Vm(VmCmd::Convert {
            vmx,
            to,
            target,
            vmid,
            storage,
            attach,
            bridge,
            host_dir,
            bus,
            format,
            no_extract,
            allow_short_extents,
            force,
            quiet,
        }) => {
            if attach && target != VmTarget::Proxmox {
                bail!("--attach is for --target proxmox");
            }
            let proxmox = vmid.map(|vmid| ProxmoxTarget {
                vmid,
                storage,
                bridge,
                attach,
            });
            let bus = match bus {
                BusArg::Auto => TargetBus::Auto,
                BusArg::Sata => TargetBus::Sata,
                BusArg::VirtioScsi => TargetBus::VirtioScsi,
                BusArg::VirtioBlk => TargetBus::VirtioBlk,
            };
            let format = match format {
                OutFormat::Raw => Format::Raw,
                OutFormat::Qcow2 => Format::Qcow2,
            };
            vm_convert(
                &fs,
                &vmx,
                &to,
                target,
                proxmox,
                host_dir,
                bus,
                format,
                no_extract,
                allow_short_extents,
                force,
                quiet,
            )
        }
        Cmd::Extract {
            path,
            output,
            format,
            cluster_size,
            no_follow_descriptor,
            allow_short_extents,
            force,
            quiet,
        } => {
            let format = match format {
                Some(OutFormat::Raw) => Format::Raw,
                Some(OutFormat::Qcow2) => Format::Qcow2,
                None => match output
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                {
                    _ if output.as_os_str() == "-" => Format::Raw,
                    Some(e) if matches!(e.as_str(), "raw" | "img" | "bin" | "dd") => Format::Raw,
                    _ => Format::Qcow2,
                },
            };
            let src = DiskSource::open(&fs, &path, !no_follow_descriptor)?;
            let progress = !quiet && io::stderr().is_terminal();
            // Guesses and data-loss warnings are printed even with --quiet.
            for n in &src.notes {
                eprintln!("note: {n}");
            }
            for o in src.oversized_files() {
                eprintln!(
                    "warning: {} is {} larger than the descriptor uses; the last {} of it \
                     (from offset {}) is not part of the disk and will not be extracted",
                    o.path,
                    human(o.unused()),
                    human(o.unused()),
                    o.used
                );
            }
            if allow_short_extents {
                for s in src.short_segments() {
                    eprintln!(
                        "warning: {} is {} short of what the descriptor claims; \
                         the last {} of it will be written as zeros",
                        s.path,
                        human(s.missing()),
                        human(s.missing())
                    );
                }
            }
            if !quiet {
                if let Some(d) = &src.descriptor {
                    eprintln!("{d}: VMDK descriptor, extracting:");
                    for s in &src.segments {
                        eprintln!("  {} ({})", s.path, human(s.len));
                    }
                }
                eprintln!(
                    "Extracting {} ({}) to {} as {}",
                    path,
                    human(src.size),
                    output.display(),
                    if format == Format::Raw {
                        "raw"
                    } else {
                        "qcow2"
                    }
                );
            }
            let opts = ExportOptions {
                format,
                cluster_bits: cluster_size.trailing_zeros(),
                progress,
                overwrite: force,
                allow_short_extents,
            };
            let stats = export::export(&fs, &src, &output, &opts)?;
            if !quiet {
                eprintln!(
                    "Done: {} virtual, {} allocated data read, {} unallocated skipped, output {}",
                    human(stats.virtual_size),
                    human(stats.data_read),
                    human(stats.holes),
                    human(stats.output_size)
                );
            }
            if src.missing() > 0 {
                eprintln!(
                    "warning: {} of the disk was zero-filled because the flat file is too short",
                    human(src.missing())
                );
            }
            Ok(())
        }
    }
}

/// Find the .vmx: the path itself, or the only .vmx in a folder.
fn find_vmx(fs: &Filesystem, path: &str) -> Result<String> {
    let inode = fs.lookup(path, true)?;
    if !inode.is_dir() {
        return Ok(path.to_owned());
    }
    let dir = path.trim_end_matches('/');
    let found: Vec<String> = fs
        .read_dir(&inode)?
        .into_iter()
        .filter(|e| e.name.to_ascii_lowercase().ends_with(".vmx"))
        .map(|e| format!("{dir}/{}", e.name))
        .collect();
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("no .vmx file in {path}"),
        many => bail!(
            "several .vmx files in {path}; choose one: {}",
            many.join(", ")
        ),
    }
}

/// The parsed .vmx and the datastore path of each of its disks (or the
/// name of the other datastore it is on).
type VmDisks = Vec<(vmx::VmDisk, std::result::Result<String, String>)>;

fn load_vm(fs: &Filesystem, path: &str) -> Result<(String, vmx::VmConfig, VmDisks)> {
    let vmx_path = find_vmx(fs, path)?;
    let inode = fs.lookup(&vmx_path, true)?;
    if inode.size > 1 << 20 {
        bail!("{vmx_path} is too large to be a .vmx file");
    }
    let text = fs.read_all(&inode, 1 << 20)?;
    let cfg = Vmx::parse(&String::from_utf8_lossy(&text)).config();
    let dir = vmx_path.rsplit_once('/').map_or("/", |(d, _)| d);
    let label = fs.info.label.clone();
    let uuid = format_uuid(&fs.info.uuid);
    let disks = cfg
        .disks
        .iter()
        .map(|d| (d.clone(), vmx::disk_path(&d.file, dir, &label, &uuid)))
        .collect();
    Ok((vmx_path, cfg, disks))
}

fn vm_show(fs: &Filesystem, path: &str) -> Result<()> {
    let (vmx_path, cfg, disks) = load_vm(fs, path)?;
    println!("{vmx_path}");
    println!("  Name:     {}", cfg.name);
    println!(
        "  Memory:   {}",
        cfg.memory_mb
            .map_or("not set".into(), |m| format!("{m} MiB"))
    );
    println!(
        "  CPUs:     {} ({} socket(s) x {} core(s))",
        cfg.vcpus,
        cfg.sockets(),
        cfg.cores_per_socket
    );
    println!(
        "  Firmware: {}{}",
        if cfg.efi { "UEFI" } else { "BIOS" },
        if cfg.secure_boot { ", Secure Boot" } else { "" }
    );
    println!(
        "  Guest OS: {} (Proxmox ostype {})",
        if cfg.guest_os.is_empty() {
            "unknown"
        } else {
            &cfg.guest_os
        },
        cfg.proxmox_ostype()
    );
    for n in &cfg.nics {
        println!(
            "  NIC {}:    {} {}",
            n.index,
            n.model,
            n.mac.as_deref().unwrap_or("(no MAC)")
        );
    }
    if disks.is_empty() {
        println!("  No disks.");
    }
    for (d, p) in &disks {
        let ctrl = d
            .controller_model
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        print!("  Disk {}{ctrl}: ", d.slot());
        match p {
            Err(ds) => println!("{} -- on datastore {ds}, not this one", d.file),
            Ok(p) => match DiskSource::open(fs, p, true) {
                Ok(src) => {
                    println!("{p}, {}", human(src.size));
                    for n in &src.notes {
                        println!("      note: {n}");
                    }
                }
                Err(e) => println!("{p} -- cannot extract: {e}"),
            },
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn vm_convert(
    fs: &Filesystem,
    path: &str,
    to: &std::path::Path,
    target: VmTarget,
    proxmox: Option<ProxmoxTarget>,
    host_dir: Option<String>,
    bus: TargetBus,
    format: Format,
    no_extract: bool,
    allow_short_extents: bool,
    force: bool,
    quiet: bool,
) -> Result<()> {
    let (vmx_path, cfg, disks) = load_vm(fs, path)?;
    if disks.is_empty() {
        bail!("{vmx_path} has no disks");
    }
    // Open every disk before extracting any, so problems show up at once.
    let mut sources = Vec::new();
    let mut problems = Vec::new();
    for (d, p) in &disks {
        match p {
            Err(ds) => problems.push(format!(
                "{} ({}) is on datastore {ds}; give that datastore's devices with -d too, \
                 or convert it separately",
                d.slot(),
                d.file
            )),
            Ok(p) => match DiskSource::open(fs, p, true) {
                Ok(src) => {
                    if src.missing() > 0 && !allow_short_extents {
                        problems.push(format!(
                            "{} ({p}): flat file is {} short of the descriptor; \
                             --allow-short-extents writes the missing part as zeros",
                            d.slot(),
                            human(src.missing())
                        ));
                    }
                    sources.push((d.clone(), p.clone(), src));
                }
                Err(e) => problems.push(format!("{} ({p}): {e}", d.slot())),
            },
        }
    }
    if !problems.is_empty() {
        bail!("cannot convert {vmx_path}:\n  {}", problems.join("\n  "));
    }

    std::fs::create_dir_all(to).with_context(|| format!("cannot create {}", to.display()))?;
    let to = to.canonicalize()?;
    let ext = if format == Format::Raw {
        "raw"
    } else {
        "qcow2"
    };
    let mut converted: Vec<ConvertedDisk> = Vec::new();
    for (d, p, src) in &sources {
        for n in &src.notes {
            eprintln!("note: {n}");
        }
        let stem = p.rsplit('/').next().unwrap_or(p);
        let stem = stem.strip_suffix(".vmdk").unwrap_or(stem);
        let mut image = format!("{stem}.{ext}");
        let mut k = 1;
        while converted.iter().any(|c| c.image == image) {
            image = format!("{stem}_{k}.{ext}");
            k += 1;
        }
        let out = to.join(&image);
        if no_extract {
            if !out.exists() {
                bail!(
                    "{} is missing (drop --no-extract to create it)",
                    out.display()
                );
            }
        } else {
            if !quiet {
                eprintln!(
                    "{}: {p} ({}) -> {}",
                    d.slot(),
                    human(src.size),
                    out.display()
                );
            }
            let opts = ExportOptions {
                format,
                cluster_bits: 16,
                progress: !quiet && io::stderr().is_terminal(),
                overwrite: force,
                allow_short_extents,
            };
            let stats = export::export(fs, src, &out, &opts)?;
            if !quiet {
                eprintln!(
                    "  done: {} allocated data read, output {}",
                    human(stats.data_read),
                    human(stats.output_size)
                );
            }
        }
        converted.push(ConvertedDisk {
            disk: d.clone(),
            image,
            qcow2: format == Format::Qcow2,
        });
    }

    let name = cfg.safe_name();
    let (script_name, script) = match target {
        VmTarget::Qemu => (
            format!("start-{name}.sh"),
            vmx::qemu_script(&cfg, &converted, bus, &vmx_path),
        ),
        VmTarget::Proxmox => {
            let t = proxmox.context("--vmid is needed for --target proxmox")?;
            let dir = host_dir.unwrap_or_else(|| to.display().to_string());
            (
                format!("proxmox-{name}.sh"),
                vmx::proxmox_script(&cfg, &converted, bus, &t, &dir, &vmx_path),
            )
        }
    };
    let script_path = to.join(&script_name);
    if script_path.exists() && !force {
        bail!(
            "{} already exists (use --force to overwrite)",
            script_path.display()
        );
    }
    std::fs::write(&script_path, script)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))?;
    }
    // Keep the original configuration next to the images for reference.
    let vmx_copy = to.join(format!("{name}.vmx"));
    if !vmx_copy.exists() || force {
        let inode = fs.lookup(&vmx_path, true)?;
        std::fs::write(&vmx_copy, fs.read_all(&inode, 1 << 20)?)?;
    }
    println!("Wrote {}", script_path.display());
    match target {
        VmTarget::Qemu => println!("Review it, then run it to start the VM."),
        VmTarget::Proxmox => println!("Review it, then run it on the Proxmox host as root."),
    }
    Ok(())
}

fn info(fs: &Filesystem) -> Result<()> {
    let lvm = fs.lvm();
    for e in &lvm.extents {
        println!("Extent {}:", e.path.display());
        println!(
            "  Partition:      {:?} at offset {:#x}",
            e.scheme, e.partition_offset
        );
        println!("  Volume UUID:    {}", format_uuid(&e.info.uuid));
        println!("  Volume version: {}", e.info.version);
        println!("  LUN:            {}", e.info.lun);
        println!(
            "  Segments:       {}..={} ({})",
            e.info.first_segment,
            e.info.last_segment,
            human(e.size())
        );
    }
    println!("Logical volume:");
    println!("  UUID:           {}", format_uuid(&lvm.uuid));
    println!("  Size:           {}", human(lvm.size));
    println!(
        "  Extents:        {} of {}",
        lvm.extents.len(),
        lvm.num_extents
    );
    let i = &fs.info;
    println!("Filesystem:");
    println!("  Label:          {}", i.label);
    println!("  UUID:           {}", format_uuid(&i.uuid));
    println!("  Version:        {} (volume {})", i.version, i.vol_version);
    println!("  Block size:     {}", human(i.block_size));
    println!("  Sub-block size: {}", human(u64::from(i.subblock_size)));
    println!("  Created:        {}", fmt_time(i.ctime));
    println!("Resource files:");
    for r in fs.resource_files() {
        let h = &r.header;
        println!(
            "  {:<8} items/entry={} entries/area={} areas={} item size={} total={}",
            r.name, h.items_per_entry, h.entries_per_area, h.area_count, h.data_size, h.total_items
        );
    }
    Ok(())
}

fn ls(fs: &Filesystem, path: &str, long: bool, all: bool, recursive: bool) -> Result<()> {
    let dir = fs.lookup(path, true)?;
    if !dir.is_dir() {
        if long {
            println!(
                "{} {:>15} {} {}",
                mode_string(&dir),
                dir.size,
                fmt_time(dir.mtime),
                path
            );
        } else {
            println!("{path}");
        }
        return Ok(());
    }
    let mut out = io::stdout().lock();
    let mut entries = fs.read_dir(&dir)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut subdirs = Vec::new();
    if recursive {
        writeln!(out, "{path}:")?;
    }
    for e in &entries {
        if !all && e.name.starts_with('.') {
            continue;
        }
        let child = if long || recursive {
            Some(fs.inode(e.block_id))
        } else {
            None
        };
        if long {
            match &child {
                Some(Ok(i)) => {
                    let mut name = e.name.clone();
                    if i.file_type == FileType::Symlink {
                        name = format!(
                            "{name} -> {}",
                            fs.read_link(i).unwrap_or_else(|_| "?".into())
                        );
                    }
                    writeln!(
                        out,
                        "{} {:>3} {:>5} {:>5} {:>15} {} {}",
                        mode_string(i),
                        i.nlink,
                        i.uid,
                        i.gid,
                        i.size,
                        fmt_time(i.mtime),
                        name
                    )?;
                }
                Some(Err(err)) => writeln!(out, "?????????? {:>48} {} ({err})", "", e.name)?,
                None => unreachable!(),
            }
        } else {
            writeln!(out, "{}", e.name)?;
        }
        if recursive
            && e.name != "."
            && e.name != ".."
            && matches!(&child, Some(Ok(i)) if i.file_type == FileType::Directory)
        {
            subdirs.push(format!("{}/{}", path.trim_end_matches('/'), e.name));
        }
    }
    drop(out);
    for d in subdirs {
        println!();
        if let Err(err) = ls(fs, &d, long, all, true) {
            eprintln!("vmfs6: {d}: {err:#}");
        }
    }
    Ok(())
}

fn print_stat(path: &str, i: &Inode) {
    println!("  File: {path}");
    println!(
        "  Type: {:?}   Mode: {:o} ({})",
        i.file_type,
        i.mode & 0o7777,
        mode_string(i)
    );
    println!("  Size: {} ({})", i.size, human(i.size));
    println!(
        "  Inode: {:#010x}   Gen: {}   Links: {}",
        i.id, i.id2, i.nlink
    );
    println!("  Uid: {}   Gid: {}", i.uid, i.gid);
    println!(
        "  Block size: {}   Blocks: {}   TBZ: {}",
        i.blk_size, i.blk_count, i.tbz
    );
    let addr = i
        .addressing()
        .map(|a| format!("{a:?}"))
        .unwrap_or_else(|e| e.to_string());
    println!("  Addressing: {addr} (zla {})", i.zla);
    println!("  Modify: {}", fmt_time(i.mtime));
    println!("  Change: {}", fmt_time(i.ctime));
    println!("  Access: {}", fmt_time(i.atime));
}

fn cat(fs: &Filesystem, path: &str) -> Result<()> {
    let inode = fs.lookup(path, true)?;
    if inode.is_dir() {
        bail!("{path} is a directory");
    }
    let mut out = io::stdout().lock();
    let mut buf = vec![0u8; 4 << 20];
    let mut pos = 0;
    while pos < inode.size {
        let n = fs.read_at(&inode, pos, &mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        pos += n as u64;
    }
    out.flush()?;
    Ok(())
}

fn map(fs: &Filesystem, path: &str) -> Result<()> {
    let inode = fs.lookup(path, true)?;
    println!("{:>16} {:>16}  location", "file offset", "length");
    let mut pos = 0u64;
    let mut cur: Option<(u64, u64, Run)> = None;
    let print = |(start, len, run): (u64, u64, Run)| match run {
        Run::Hole => println!("{start:>#16x} {len:>#16x}  hole"),
        Run::Volume(v) => println!("{start:>#16x} {len:>#16x}  volume {v:#x}"),
        Run::Inline(_) => println!("{start:>#16x} {len:>#16x}  inline"),
    };
    while pos < inode.size {
        let m = fs.map(&inode, pos)?;
        cur = match cur {
            Some((s, l, Run::Hole)) if m.run == Run::Hole => Some((s, l + m.len, Run::Hole)),
            Some((s, l, Run::Volume(v))) if m.run == Run::Volume(v + l) => {
                Some((s, l + m.len, Run::Volume(v)))
            }
            Some(c) => {
                print(c);
                Some((pos, m.len, m.run))
            }
            None => Some((pos, m.len, m.run)),
        };
        pos += m.len;
    }
    if let Some(c) = cur {
        print(c);
    }
    Ok(())
}
