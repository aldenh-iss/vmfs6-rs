//! Filesystems on the local machine, for choosing where to extract to.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFs {
    pub mount: PathBuf,
    pub fstype: String,
    pub free: u64,
    pub total: u64,
}

/// Filesystem types that never hold user data.
const PSEUDO: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "securityfs",
    "debugfs",
    "tracefs",
    "pstore",
    "bpf",
    "mqueue",
    "hugetlbfs",
    "configfs",
    "fusectl",
    "autofs",
    "efivarfs",
    "binfmt_misc",
    "rpc_pipefs",
    "nsfs",
    "cgroup",
    "cgroup2",
    "ramfs",
    "squashfs",
    "overlay",
    "selinuxfs",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "tmpfs",
];

/// Undo the octal escapes /proc/self/mounts uses for spaces and the like.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8)
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One line of a mounts table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub device: String,
    pub mount: PathBuf,
    pub fstype: String,
}

/// Every line of a mounts table (`/proc/self/mounts` format).
pub fn parse_mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let device = unescape(f.next()?);
            let mount = PathBuf::from(unescape(f.next()?));
            let fstype = f.next()?.to_owned();
            Some(Mount {
                device,
                mount,
                fstype,
            })
        })
        .collect()
}

/// Free and total bytes of the filesystem holding `path`.
pub fn space(path: &Path) -> Option<(u64, u64)> {
    let st = nix::sys::statvfs::statvfs(path).ok()?;
    let frag = st.fragment_size() as u64;
    Some((
        (st.blocks_available() as u64).saturating_mul(frag),
        (st.blocks() as u64).saturating_mul(frag),
    ))
}

fn hidden_mount(m: &Path) -> bool {
    let s = m.to_string_lossy();
    // System areas; removable media under /run/media stays.
    [
        "/proc",
        "/sys",
        "/dev",
        "/run",
        "/boot",
        "/efi",
        "/snap",
        "/var/lib/docker",
    ]
    .iter()
    .any(|p| s == *p || s.starts_with(&format!("{p}/")))
        && !s.starts_with("/run/media/")
}

/// Real filesystems mounted on this machine, one per device (several
/// mounts of one device, such as btrfs subvolumes, show as the shortest
/// mount point).
pub fn local_filesystems() -> Vec<LocalFs> {
    let text = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let mut mounts: Vec<Mount> = parse_mounts(&text)
        .into_iter()
        .filter(|m| !PSEUDO.contains(&m.fstype.as_str()) && !hidden_mount(&m.mount))
        .collect();
    mounts.sort_by_key(|m| m.mount.as_os_str().len());
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<LocalFs> = Vec::new();
    for Mount {
        device,
        mount,
        fstype,
    } in mounts
    {
        // Devices like "tmpfs" or "none" are not unique; real ones start with '/'
        // or name a network share.
        if device.contains('/') || device.contains(':') {
            if seen.contains(&device) {
                continue;
            }
            seen.push(device);
        }
        if out.iter().any(|f| f.mount == mount) {
            continue;
        }
        let Some((free, total)) = space(&mount) else {
            continue;
        };
        if total == 0 {
            continue;
        }
        out.push(LocalFs {
            mount,
            fstype,
            free,
            total,
        });
    }
    out.sort_by(|a, b| a.mount.cmp(&b.mount));
    out
}

/// The mount point and type of the filesystem `path` is on (the longest
/// mount point that is a prefix of it), from all mounts.
pub fn filesystem_of(path: &Path) -> Option<(PathBuf, String)> {
    let text = std::fs::read_to_string("/proc/self/mounts").ok()?;
    parse_mounts(&text)
        .into_iter()
        .filter(|m| path.starts_with(&m.mount))
        .max_by_key(|m| m.mount.as_os_str().len())
        .map(|m| (m.mount, m.fstype))
}

/// `path`, or its nearest ancestor that exists (for a folder still to be
/// created).
pub fn existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| p.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mounts() {
        let m = parse_mounts(
            "/dev/sda2 / ext4 rw 0 0\nproc /proc proc rw 0 0\n\
             /dev/sdb1 /mnt/my\\040disk xfs rw 0 0\n",
        );
        assert_eq!(m.len(), 3);
        assert_eq!(m[2].mount, PathBuf::from("/mnt/my disk"));
        assert_eq!(
            (m[2].device.as_str(), m[2].fstype.as_str()),
            ("/dev/sdb1", "xfs")
        );
    }

    #[test]
    fn hides_system_mounts() {
        assert!(hidden_mount(Path::new("/boot/efi")));
        assert!(hidden_mount(Path::new("/run/user/1000")));
        assert!(!hidden_mount(Path::new("/run/media/me/usb")));
        assert!(!hidden_mount(Path::new("/home")));
    }

    #[test]
    fn finds_real_filesystems() {
        let all = local_filesystems();
        assert!(!all.is_empty(), "no filesystems found");
        assert!(all.iter().all(|f| f.total > 0 && f.free <= f.total));
        let mounts: Vec<_> = all.iter().map(|f| &f.mount).collect();
        let mut dedup = mounts.clone();
        dedup.dedup();
        assert_eq!(mounts, dedup);
        let (m, _) = filesystem_of(Path::new("/")).unwrap();
        assert_eq!(m, PathBuf::from("/"));
    }
}
