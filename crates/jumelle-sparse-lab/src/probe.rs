//! Allocation granularity probe: how much does the filesystem allocate for one small write
//! into a hole, and which ranges does it then report as data?

use crate::{fsx, root::LabRoot};
use cap_std::fs::OpenOptions;
use std::{
    io::{self, Seek, SeekFrom, Write},
    path::Path,
};

/// Result of one probe.
#[derive(Debug)]
pub struct Granularity {
    pub fs: String,
    pub islands: u64,
    pub island_bytes: u64,
    pub spacing: u64,
    pub allocated: u64,
    pub reported_extents: usize,
    pub reported_bytes: u64,
}

/// Writes `islands` blocks of `island_bytes` bytes, `spacing` apart, into a new sparse file
/// under a fresh root in `parent`, flushes it, and reads back allocation and extents.
pub fn granularity(parent: &Path, island_bytes: u64, spacing: u64) -> io::Result<Granularity> {
    let islands = 16u64;
    let root = LabRoot::create(parent)?;
    let dir = root.dst()?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    let mut file = dir.open_with("probe.bin", &opts)?.into_std();
    fsx::mark_sparse(&file)?;
    let len = islands * spacing;
    file.set_len(len)?;
    let block = vec![0xa5u8; island_bytes as usize];
    for i in 0..islands {
        file.seek(SeekFrom::Start(i * spacing))?;
        file.write_all(&block)?;
    }
    file.sync_all()?;
    let (fs, _) = fsx::fs_info(&file)?;
    let extents = fsx::data_extents(&file, len, usize::MAX)?;
    Ok(Granularity {
        fs,
        islands,
        island_bytes,
        spacing,
        allocated: fsx::allocated_bytes(&file)?,
        reported_extents: extents.len(),
        reported_bytes: extents.iter().map(|e| e.len).sum(),
    })
}
