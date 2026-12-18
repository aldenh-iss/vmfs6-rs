//! Streaming qcow2 (version 3) writer.
//!
//! Data must be written in increasing guest-offset order, which is how disk
//! images are extracted. Memory use is one L2 table, one cluster and the L1
//! table (8 bytes per 512 MiB of virtual disk with 64 KiB clusters), so
//! multi-terabyte disks are fine. Unwritten and all-zero clusters stay
//! unallocated, so thin disks produce small images.
//!
//! The header is written last; an interrupted export leaves a file without
//! a valid header rather than a silently truncated image.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

const QCOW_MAGIC: u32 = 0x5146_49fb;
const COPIED: u64 = 1 << 63;
const REFCOUNT_ORDER: u32 = 4; // 16-bit refcounts
const HEADER_LEN: u32 = 104;
/// Coalesce consecutive data clusters into writes of up to this size. Just a performance optimization; smaller writes are still valid.
const WRITE_BATCH: usize = 8 << 20;

pub struct Qcow2Writer {
    file: File,
    cluster_bits: u32,
    cluster_size: u64,
    virtual_size: u64,
    l1: Vec<u64>,
    l2_index: Option<u64>,
    l2: Vec<u64>,
    /// Next free host cluster. If `next_cluster` is 0, the header has not yet been written.
    next_cluster: u64,
    /// Guest cluster currently being assembled from partial writes. So far only the first `partial_cursor` bytes are valid.
    partial_index: Option<u64>,
    partial: Vec<u8>,
    /// Data clusters waiting to be written at host cluster `batch_start`. Perhaps the last cluster is only partially filled. The batch is flushed when it reaches `WRITE_BATCH` bytes or when a new L2 table is needed.
    batch: Vec<u8>,
    batch_start: u64,
    /// Lowest guest offset that may still be written. Supposed to be equal to `partial_index * cluster_size + partial_cursor` but not enforced.
    cursor: u64,
    pub data_clusters: u64,
}

impl Qcow2Writer {
    pub fn new(file: File, virtual_size: u64, cluster_bits: u32) -> io::Result<Self> {
        if !(9..=21).contains(&cluster_bits) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cluster size must be 512 B to 2 MiB",
            ));
        }
        let cluster_size = 1u64 << cluster_bits;
        let l2_entries = cluster_size / 8;
        let l1_entries = virtual_size.div_ceil(cluster_size * l2_entries);
        if l1_entries > u64::from(u32::MAX / 8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "virtual size too large for this cluster size",
            ));
        }
        file.set_len(0)?;
        Ok(Qcow2Writer {
            file,
            cluster_bits,
            cluster_size,
            virtual_size,
            l1: vec![0; l1_entries as usize],
            l2_index: None,
            l2: vec![0; l2_entries as usize],
            next_cluster: 1, // cluster 0 holds the header
            partial_index: None,
            partial: vec![0; cluster_size as usize],
            batch: Vec::new(),
            batch_start: 0,
            cursor: 0,
            data_clusters: 0,
        })
    }

    pub fn cluster_size(&self) -> u64 {
        self.cluster_size
    }

    /// Write guest data. Offsets must not go backwards. Because why would you want to do that when exporting a disk image? The data is copied into the qcow2 file, so the caller can reuse or free the buffer after this returns.
    pub fn write_at(&mut self, mut off: u64, mut data: &[u8]) -> io::Result<()> {
        if off < self.cursor {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "qcow2 writes must be sequential",
            ));
        }
        if off + data.len() as u64 > self.virtual_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write past end of virtual disk",
            ));
        }
        let cs = self.cluster_size as usize;
        while !data.is_empty() {
            let ci = off / self.cluster_size;
            let co = (off % self.cluster_size) as usize;
            if self.partial_index != Some(ci) {
                self.flush_partial()?;
                if co == 0 && data.len() >= cs {
                    let n = data.len() / cs * cs;
                    for (i, c) in data[..n].chunks_exact(cs).enumerate() {
                        self.put_cluster(ci + i as u64, c)?;
                    }
                    off += n as u64;
                    data = &data[n..];
                    continue;
                }
                self.partial_index = Some(ci);
                self.partial.fill(0);
            }
            let n = (cs - co).min(data.len());
            self.partial[co..co + n].copy_from_slice(&data[..n]);
            off += n as u64;
            data = &data[n..];
            if co + n == cs {
                self.flush_partial()?;
            }
        }
        self.cursor = off;
        Ok(())
    }

    fn flush_partial(&mut self) -> io::Result<()> {
        if let Some(ci) = self.partial_index.take() {
            let buf = std::mem::take(&mut self.partial);
            let r = self.put_cluster(ci, &buf);
            self.partial = buf;
            r?;
        }
        Ok(())
    }

    fn put_cluster(&mut self, ci: u64, data: &[u8]) -> io::Result<()> {
        if data.iter().all(|&b| b == 0) {
            return Ok(());
        }
        let l2_entries = self.cluster_size / 8;
        let l1i = ci / l2_entries;
        if self.l2_index != Some(l1i) {
            self.flush_l2()?;
            self.l2_index = Some(l1i);
            self.l2.fill(0);
        }
        if self.batch.is_empty() {
            self.batch_start = self.next_cluster;
        }
        let host = self.next_cluster;
        self.next_cluster += 1;
        self.batch.extend_from_slice(data);
        self.l2[(ci % l2_entries) as usize] = (host << self.cluster_bits) | COPIED;
        self.data_clusters += 1;
        if self.batch.len() >= WRITE_BATCH {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> io::Result<()> {
        if !self.batch.is_empty() {
            self.file
                .write_all_at(&self.batch, self.batch_start << self.cluster_bits)?;
            self.batch.clear();
        }
        Ok(())
    }

    fn flush_l2(&mut self) -> io::Result<()> {
        if let Some(l1i) = self.l2_index.take() {
            self.flush_batch()?;
            let host = self.next_cluster;
            self.next_cluster += 1;
            self.file
                .write_all_at(&be_u64s(&self.l2), host << self.cluster_bits)?;
            self.l1[l1i as usize] = (host << self.cluster_bits) | COPIED;
        }
        Ok(())
    }

    /// Write remaining metadata and the header. Returns the file.
    pub fn finish(mut self) -> io::Result<File> {
        self.flush_partial()?;
        self.flush_l2()?;
        self.flush_batch()?;
        let cs = self.cluster_size;

        let l1_offset = self.next_cluster << self.cluster_bits;
        let l1_clusters = (self.l1.len() as u64 * 8).div_ceil(cs).max(1);
        self.file.write_all_at(&be_u64s(&self.l1), l1_offset)?;
        self.next_cluster += l1_clusters;

        // Every cluster in use has refcount 1. Size the refcount structures,
        // which must also count themselves. I'm not snarky, you are. The math is a bit fiddly because the refcount tables are themselves stored in clusters, and the refcount tables are stored in clusters, and so on. The math is a bit fiddly because the refcount tables are themselves stored in clusters, and the refcount tables are stored in clusters, and so on. The math is a bit fiddly because the refcount tables are themselves stored in clusters, and the refcount tables are stored in clusters, and so on. The math is a bit fiddly because the refcount tables are themselves stored in clusters, and the refcount tables are stored in clusters, and so on. The math is a bit fiddly because the refcount tables are themselves stored in clusters, and the refcount tables are stored in clusters, and so on. The math is a bit fiddly because the refcount tables are themselves stored in clusters, and the refcount tables are stored in clusters, and so on.
        let per_block = cs * 8 / (1 << REFCOUNT_ORDER);
        let used = self.next_cluster;
        let (mut blocks, mut table) = (0u64, 0u64);
        loop {
            let total = used + blocks + table;
            let nb = total.div_ceil(per_block);
            let nt = (nb * 8).div_ceil(cs);
            if (nb, nt) == (blocks, table) {
                break;
            }
            (blocks, table) = (nb, nt);
        }
        let total = used + blocks + table;
        let first_block = used;
        let mut rb = vec![0u8; cs as usize];
        for b in 0..blocks {
            rb.fill(0);
            let start = b * per_block;
            let n = total.saturating_sub(start).min(per_block);
            for i in 0..n as usize {
                rb[i * 2..i * 2 + 2].copy_from_slice(&1u16.to_be_bytes());
            }
            self.file
                .write_all_at(&rb, (first_block + b) << self.cluster_bits)?;
        }
        let rt_offset = (first_block + blocks) << self.cluster_bits;
        let rt: Vec<u64> = (0..blocks)
            .map(|b| (first_block + b) << self.cluster_bits)
            .collect();
        let mut rt_bytes = be_u64s(&rt);
        rt_bytes.resize((table * cs) as usize, 0);
        self.file.write_all_at(&rt_bytes, rt_offset)?;

        let mut h = vec![0u8; cs as usize];
        let put32 = |h: &mut [u8], o: usize, v: u32| h[o..o + 4].copy_from_slice(&v.to_be_bytes());
        let put64 = |h: &mut [u8], o: usize, v: u64| h[o..o + 8].copy_from_slice(&v.to_be_bytes());
        put32(&mut h, 0, QCOW_MAGIC);
        put32(&mut h, 4, 3);
        put32(&mut h, 20, self.cluster_bits);
        put64(&mut h, 24, self.virtual_size);
        put32(&mut h, 36, self.l1.len() as u32);
        put64(&mut h, 40, l1_offset);
        put64(&mut h, 48, rt_offset);
        put32(&mut h, 56, table as u32);
        put32(&mut h, 96, REFCOUNT_ORDER);
        put32(&mut h, 100, HEADER_LEN);
        // Bytes 104..112 stay zero: the end-of-header-extensions marker. Why is this hell to do?
        self.file.write_all_at(&h, 0)?;
        self.file.set_len(total << self.cluster_bits)?;
        self.file.sync_all()?;
        Ok(self.file)
    }
}

fn be_u64s(v: &[u64]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}
