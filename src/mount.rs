//! Read-only FUSE mount of a VMFS6 filesystem.
//!
//! FUSE inode numbers are VMFS file-descriptor block ids, so no lookup table
//! is needed; the root directory (block id 4) is presented as inode 1.
//! Open files and directories keep a snapshot of their inode / entries for
//! the lifetime of the handle.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType as FuseType, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEntry, ReplyOpen, ReplyStatfs, Request, SessionACL,
};

use crate::block::BlockId;
use crate::dir::DirEntry;
use crate::error::Error;
use crate::fs::{Filesystem, Usage};
use crate::inode::{FileType, Inode};

const TTL: Duration = Duration::from_secs(1);
const ROOT_ID: u64 = 4; // BlockId::descriptor(0, 0)
/// Largest single read we will serve (the kernel asks for far less).
const MAX_READ: u32 = 16 << 20;

fn to_ino(id: BlockId) -> INodeNo {
    if id.0 == ROOT_ID {
        INodeNo::ROOT
    } else {
        INodeNo(id.0)
    }
}

fn to_id(ino: INodeNo) -> BlockId {
    if ino == INodeNo::ROOT {
        BlockId(ROOT_ID)
    } else {
        BlockId(u64::from(ino))
    }
}

fn errno(e: &Error) -> Errno {
    match e {
        Error::NotFound(_) => Errno::ENOENT,
        Error::NotADirectory(_) => Errno::ENOTDIR,
        Error::Io(io) => Errno::from(io.kind()),
        Error::Invalid(_) => Errno::EINVAL,
        Error::Corrupt(_) | Error::Unsupported(_) => Errno::EIO,
    }
}
// Best of lucky, the kernel doesn't care about the difference between ENOENT and ENOTDIR, so we can just return ENOENT for both. The kernel will return EISDIR if you try to open a directory as a file, so we don't need to worry about that either.
fn kind(t: FileType) -> FuseType {
    match t {
        FileType::Directory => FuseType::Directory,
        FileType::Symlink => FuseType::Symlink,
        _ => FuseType::RegularFile,
    }
}

fn time(t: u32) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(u64::from(t))
}

pub struct MountOptions {
    /// Let other users (and root) access the mount. Non-root users need
    /// `user_allow_other` in /etc/fuse.conf.
    pub allow_other: bool,
    pub threads: usize,
}

pub struct VmfsFuse {
    fs: Filesystem,
    usage: Option<Usage>,
    next_fh: AtomicU64,
    files: Mutex<HashMap<u64, Arc<Inode>>>,
    dirs: Mutex<HashMap<u64, Arc<Vec<DirEntry>>>>,
}

impl VmfsFuse {
    pub fn new(fs: Filesystem) -> Self {
        let usage = fs.usage().ok();
        VmfsFuse {
            fs,
            usage,
            next_fh: AtomicU64::new(1),
            files: Mutex::new(HashMap::new()),
            dirs: Mutex::new(HashMap::new()),
        }
    }

    fn report(&self, what: &str, id: BlockId, e: &Error) -> Errno {
        let n = errno(e);
        if n == Errno::EIO {
            eprintln!("vmfs6: {what} inode {:#x}: {e}", id.0);
        }
        n
    }
    //Ohhhh hope you like this code, because I wrote it in a hurry and it is not very good. But it works, and it is better than nothing.
    fn attr(&self, i: &Inode) -> FileAttr {
        FileAttr {
            ino: to_ino(BlockId(u64::from(i.id))),
            size: i.size,
            blocks: i.blk_count.saturating_mul(i.blk_size) / 512,
            atime: time(i.atime),
            mtime: time(i.mtime),
            ctime: time(i.ctime),
            crtime: time(i.ctime),
            kind: kind(i.file_type),
            perm: (i.mode & 0o7777) as u16,
            nlink: i.nlink.max(1),
            uid: i.uid,
            gid: i.gid,
            rdev: 0,
            flags: 0,
            blksize: 64 << 10,
        }
    }

    fn inode(&self, ino: INodeNo) -> Result<Inode, Error> {
        let id = to_id(ino);
        let mut i = self.fs.inode(id)?;
        // Use the id we were asked for, so the root keeps inode number 1
        // even if its on-disk id field disagrees.
        i.id = id.0 as u32;
        Ok(i)
    }

    fn new_fh(&self) -> u64 {
        self.next_fh.fetch_add(1, Ordering::Relaxed)
    }
}

impl fuser::Filesystem for VmfsFuse {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let pid = to_id(parent);
        let result = self.inode(parent).and_then(|dir| {
            let name = name.to_string_lossy();
            let e = self
                .fs
                .read_dir(&dir)?
                .into_iter()
                .find(|e| e.name == name)
                .ok_or_else(|| Error::NotFound(name.into_owned()))?;
            self.inode(to_ino(e.block_id))
        });
        match result {
            Ok(i) => reply.entry(&TTL, &self.attr(&i), Generation(u64::from(i.id2))),
            Err(e) => reply.error(self.report("lookup in", pid, &e)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.inode(ino) {
            Ok(i) => reply.attr(&TTL, &self.attr(&i)),
            Err(e) => reply.error(self.report("getattr", to_id(ino), &e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.inode(ino).and_then(|i| self.fs.read_link(&i)) {
            Ok(t) => reply.data(t.as_bytes()),
            Err(e) => reply.error(self.report("readlink", to_id(ino), &e)),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        match self.inode(ino) {
            Ok(i) if i.is_dir() => reply.error(Errno::EISDIR),
            Ok(i) => {
                let fh = self.new_fh();
                self.files.lock().unwrap().insert(fh, Arc::new(i));
                // Contents never change underneath us: let the kernel cache them.
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE);
            }
            Err(e) => reply.error(self.report("open", to_id(ino), &e)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let cached = self.files.lock().unwrap().get(&fh.0).cloned();
        let inode = match cached {
            Some(i) => i,
            None => match self.inode(ino) {
                Ok(i) => Arc::new(i),
                Err(e) => return reply.error(self.report("read", to_id(ino), &e)),
            },
        };
        if offset >= inode.size {
            return reply.data(&[]);
        }
        let len = u64::from(size.min(MAX_READ)).min(inode.size - offset) as usize;
        let mut buf = vec![0u8; len];
        match self.fs.read_at(&inode, offset, &mut buf) {
            Ok(n) => reply.data(&buf[..n]),
            Err(e) => reply.error(self.report("read", to_id(ino), &e)),
        }
    }
    //I've got spurs that jingle jangle jingle. This block is a bit of my mess, I accept that. But it works, and it is better than what happens at VMware, so I am happy with it.
    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: fuser::ReplyEmpty,
    ) {
        self.files.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.inode(ino).and_then(|d| self.fs.read_dir(&d)) {
            Ok(entries) => {
                let fh = self.new_fh();
                self.dirs.lock().unwrap().insert(fh, Arc::new(entries));
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(self.report("opendir", to_id(ino), &e)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let entries = self.dirs.lock().unwrap().get(&fh.0).cloned();
        let Some(entries) = entries else {
            return reply.error(Errno::EBADF);
        };
        for (i, e) in entries.iter().enumerate().skip(offset as usize) {
            let id = if e.name == ".." && to_id(ino).0 == ROOT_ID {
                BlockId(ROOT_ID)
            } else {
                e.block_id
            };
            if reply.add(to_ino(id), (i + 1) as u64, kind(e.file_type), &e.name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: fuser::ReplyEmpty,
    ) {
        self.dirs.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let bs = self.fs.info.block_size;
        let u = self.usage.unwrap_or(Usage {
            block_size: bs,
            total_blocks: self.fs.lvm().size / bs,
            free_blocks: 0,
            total_inodes: 0,
            free_inodes: 0,
        });
        reply.statfs(
            u.total_blocks,
            u.free_blocks,
            u.free_blocks,
            u.total_inodes,
            u.free_inodes,
            bs as u32,
            128,
            bs as u32,
        );
    }
}

fn config(opts: &MountOptions, label: &str, auto_unmount: bool) -> Config {
    let mut c = Config::default();
    c.mount_options = vec![
        MountOption::RO,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::FSName(format!("vmfs6:{label}")),
        MountOption::Subtype("vmfs6".into()),
    ];
    if auto_unmount {
        c.mount_options.push(MountOption::AutoUnmount);
    }
    if opts.allow_other {
        c.acl = SessionACL::All;
    }
    c.n_threads = Some(opts.threads.max(1));
    c
}

/// Mount in the background; the filesystem is unmounted when the returned
/// session is dropped.
pub fn spawn(
    fs: Filesystem,
    mountpoint: &Path,
    opts: &MountOptions,
) -> std::io::Result<fuser::BackgroundSession> {
    let label = fs.info.label.clone();
    fuser::spawn_mount(VmfsFuse::new(fs), mountpoint, &config(opts, &label, false))
}

/// Mount and serve requests until the filesystem is unmounted
/// (`fusermount3 -u MOUNTPOINT`). If this process dies the mount is removed
/// automatically.
pub fn run(fs: Filesystem, mountpoint: &Path, opts: &MountOptions) -> std::io::Result<()> {
    let label = fs.info.label.clone();
    fuser::mount(VmfsFuse::new(fs), mountpoint, &config(opts, &label, true))
}
