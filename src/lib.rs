//! Read-only access to VMware VMFS6 datastores.
//!
//! ```no_run
//! use vmfs6::Filesystem;
//! let fs = Filesystem::open(&["/dev/sdb1"], false)?;
//! for e in fs.read_dir(&fs.lookup("/", true)?)? {
//!     println!("{}", e.name);
//! }
//! # Ok::<(), vmfs6::Error>(())
//! ```

pub mod block;
mod bytes;
pub mod device;
pub mod dir;
pub mod error;
pub mod export;
pub mod fs;
pub mod inode;
pub mod mount;
pub mod qcow2;
pub mod vmdk;
pub mod vmx;

pub use bytes::format_uuid;
pub use error::{Error, Result};
pub use fs::Filesystem;
