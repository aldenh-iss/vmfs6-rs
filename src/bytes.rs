//! Little-endian field accessors.
//! VERY IMPORTANT: These functions panic if the offset is out of range.
//! These are only used with constant offsets into buffers whose size is fixed
//! by this crate (for example a 0x2000-byte inode), so an out-of-range offset
//! is a programming error. Offsets derived from on-disk data must use
//! [`get_le64`] instead, which returns `None` when out of range.

pub(crate) fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

pub(crate) fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

pub(crate) fn le64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

pub(crate) fn uuid(b: &[u8], off: usize) -> [u8; 16] {
    b[off..off + 16].try_into().unwrap()
}

/// Bounds-checked 64-bit read for offsets computed from on-disk values.
pub(crate) fn get_le64(b: &[u8], off: usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    Some(u64::from_le_bytes(b.get(off..end)?.try_into().ok()?))
}

/// NUL-terminated string from a fixed-size field.
pub(crate) fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Format a UUID the way VMware does (`xxxxxxxx-xxxxxxxx-xxxx-xxxxxxxxxxxx`). WOOOOO VMFS SHENANIGANS. The first three groups are little-endian words, the last two are big-endian bytes.
pub fn format_uuid(u: &[u8; 16]) -> String {
    let h =
        |r: std::ops::Range<usize>| -> String { u[r].iter().map(|b| format!("{b:02x}")).collect() };
    // VMware stores the first three groups as little-endian words.
    let w0 = le32(u, 0);
    let w1 = le32(u, 4);
    let w2 = le16(u, 8);
    format!("{w0:08x}-{w1:08x}-{w2:04x}-{}", h(10..16))
}
