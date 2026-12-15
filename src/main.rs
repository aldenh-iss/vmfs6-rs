use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use vmfs6::export::{self, DiskSource, ExportOptions, Format, human};
use vmfs6::fs::Run;
use vmfs6::inode::{FileType, Inode};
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
            // Data-loss warnings are printed even with --quiet.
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

fn type_char(t: FileType) -> char {
    match t {
        FileType::Directory => 'd',
        FileType::Symlink => 'l',
        FileType::Rdm => 'r',
        FileType::Meta => 'm',
        _ => '-',
    }
}

fn mode_string(i: &Inode) -> String {
    let m = i.mode;
    let mut s = String::new();
    s.push(type_char(i.file_type));
    for shift in [6, 3, 0] {
        let b = (m >> shift) & 7;
        s.push(if b & 4 != 0 { 'r' } else { '-' });
        s.push(if b & 2 != 0 { 'w' } else { '-' });
        s.push(if b & 1 != 0 { 'x' } else { '-' });
    }
    s
}

/// Format a Unix timestamp as UTC `YYYY-MM-DD HH:MM:SS`.
fn fmt_time(t: u32) -> String {
    let t = i64::from(t);
    let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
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
