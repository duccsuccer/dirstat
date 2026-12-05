//! Fast scanner: reads the NTFS Master File Table of a volume and rebuilds the folder tree from it.

use crate::model::{DirId, Tree, TreeBuilder};
use crate::scan::display_root_name;
use crate::scan::mft_parse::{parse_any, Extension, MftRecord, Parsed};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::mem::size_of;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, Prefix};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;
use windows::Win32::Foundation::{ERROR_MORE_DATA, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING, FILE_FLAG_SEQUENTIAL_SCAN, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS, NTFS_VOLUME_DATA_BUFFER, STARTING_VCN_INPUT_BUFFER,
};
use windows::Win32::System::IO::DeviceIoControl;

/// Record number of the volume's root directory.
const ROOT_RECORD: u64 = 5;
/// Records below this are NTFS metafiles (`$MFT`, `$LogFile`, `$Bitmap`, ...), except the root directory.
const FIRST_USER_RECORD: u64 = 24;
/// Bytes per MFT read; a power of two, so a whole number of records.
const CHUNK_BYTES: u64 = 8 << 20;
/// The volume is opened with `FILE_FLAG_NO_BUFFERING`, so read buffers are aligned to at least this (and to the
/// sector size); offsets and lengths are sector multiples by construction.
const MIN_BUFFER_ALIGN: u64 = 4096;
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
const SHARE_ALL: u32 = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0;

/// Validated NTFS volume geometry: non-zero power-of-two sector and record sizes, non-zero sector-aligned cluster
/// size, `record <= CHUNK_BYTES`, and non-negative MFT valid data length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NtfsGeometry {
    sector: u64,
    cluster: u64,
    record: u64,
    valid_data_len: u64,
}

impl NtfsGeometry {
    fn from_volume_data(data: &NTFS_VOLUME_DATA_BUFFER, letter: char) -> Result<Self, String> {
        let sector = data.BytesPerSector as u64;
        let cluster = data.BytesPerCluster as u64;
        let record = data.BytesPerFileRecordSegment as u64;
        let valid_data_len = u64::try_from(data.MftValidDataLength)
            .map_err(|_| format!("{letter}: negative MftValidDataLength ({})", data.MftValidDataLength))?;
        let ok = sector.is_power_of_two()
            && cluster > 0
            && cluster.is_multiple_of(sector)
            && record.is_power_of_two()
            && record.is_multiple_of(sector)
            && record <= CHUNK_BYTES;
        if !ok {
            return Err(format!(
                "{letter}: unexpected NTFS geometry: sector {sector}, cluster {cluster}, record {record}"
            ));
        }
        Ok(Self { sector, cluster, record, valid_data_len })
    }

    /// Power-of-two buffer alignment satisfying `FILE_FLAG_NO_BUFFERING`.
    fn align(self) -> usize {
        self.sector.max(MIN_BUFFER_ALIGN) as usize
    }
}

/// One run of the `$MFT` stream: `clusters` (> 0) clusters starting at virtual cluster `vcn`,
/// stored at logical cluster `lcn` (`None` for a sparse run).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Extent {
    vcn: u64,
    lcn: Option<u64>,
    clusters: u64,
}

/// `len` bytes read from volume byte `offset` (`None`: sparse, left zeroed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Piece {
    offset: Option<u64>,
    len: u64,
}

/// A run of whole records; its pieces, read back to back, hold records `first_record..`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Chunk {
    first_record: u64,
    pieces: Vec<Piece>,
}

/// Scans NTFS volume `letter` by reading its MFT (needs administrator rights). With `subtree`, keeps only
/// that folder and its descendants; the root is named as `walk` names it (see `root_name`). Calls `on_progress`
/// about every 100 ms with running file and allocated-byte totals.
pub fn scan_volume(
    letter: char,
    subtree: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<Tree, String> {
    let folder = match subtree {
        Some(path) => folder_components(letter, path)?,
        None => Vec::new(),
    };
    let volume = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_NO_BUFFERING.0 | FILE_FLAG_SEQUENTIAL_SCAN.0)
        .open(format!(r"\\.\{letter}:"))
        .map_err(|e| format!("cannot open volume {letter}: ({e})"))?;
    let data = volume_data(&volume).map_err(|e| format!("{letter}: is not a readable NTFS volume ({e})"))?;
    let geom = NtfsGeometry::from_volume_data(&data, letter)?;
    let extents = mft_extents(letter)?;
    let chunks = plan_chunks(&extents, geom.cluster, geom.record, geom.valid_data_len, CHUNK_BYTES);
    let records = read_records(&volume, &chunks, geom.record as usize, geom.align(), cancel, on_progress)?;
    if cancel.load(Ordering::Relaxed) {
        return Err("scan cancelled".into());
    }
    build_tree(merge_extensions(records), &root_name(letter, subtree), &folder)
}

/// Path components of `path` below the root of volume `letter`, with links and short names resolved.
/// Used only to find the folder in the MFT, never to name it.
fn folder_components(letter: char, path: &Path) -> Result<Vec<String>, String> {
    let real = std::fs::canonicalize(path).map_err(|e| format!("cannot resolve {}: {e}", path.display()))?;
    let mut parts = real.components();
    let on_volume = matches!(parts.next(), Some(Component::Prefix(p))
        if matches!(p.kind(), Prefix::VerbatimDisk(d) | Prefix::Disk(d) if (d as char).eq_ignore_ascii_case(&letter)));
    if !on_volume {
        return Err(format!("{} is not on volume {letter}:", real.display()));
    }
    Ok(parts
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect())
}

fn volume_data(volume: &File) -> windows::core::Result<NTFS_VOLUME_DATA_BUFFER> {
    let mut data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(volume.as_raw_handle()),
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some((&mut data as *mut NTFS_VOLUME_DATA_BUFFER).cast()),
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            Some(&mut returned),
            None,
        )?;
    }
    Ok(data)
}

/// Runs of the `$MFT` stream, from `FSCTL_GET_RETRIEVAL_POINTERS`.
fn mft_extents(letter: char) -> Result<Vec<Extent>, String> {
    let mft = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(format!(r"{letter}:\$MFT"))
        .map_err(|e| format!("cannot open {letter}:\\$MFT ({e})"))?;
    let mut storage = vec![0u64; 8192];
    let mut extents: Vec<Extent> = Vec::new();
    loop {
        let next_expected_vcn = extents.last().map_or(0, |e| e.vcn + e.clusters);
        let starting_vcn = i64::try_from(next_expected_vcn)
            .map_err(|_| format!("{letter}:\\$MFT VCN overflow at {next_expected_vcn}"))?;
        let input = STARTING_VCN_INPUT_BUFFER { StartingVcn: starting_vcn };
        let mut returned = 0u32;
        let result = unsafe {
            DeviceIoControl(
                HANDLE(mft.as_raw_handle()),
                FSCTL_GET_RETRIEVAL_POINTERS,
                Some((&input as *const STARTING_VCN_INPUT_BUFFER).cast()),
                size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                Some(storage.as_mut_ptr().cast()),
                (storage.len() * size_of::<u64>()) as u32,
                Some(&mut returned),
                None,
            )
        };
        let more = match result {
            Ok(()) => false,
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
            Err(e) => return Err(format!("cannot list {letter}:\\$MFT extents ({e})")),
        };
        let bytes =
            unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), storage.len() * size_of::<u64>()) };
        let got = bytes
            .get(..returned as usize)
            .and_then(|b| parse_retrieval_pointers(b, next_expected_vcn))
            .filter(|got| !got.is_empty())
            .ok_or_else(|| format!("malformed {letter}:\\$MFT extent list"))?;
        extents.extend(got);
        if !more {
            return Ok(extents);
        }
    }
}

/// Reads and parses every chunk on rayon workers while this thread reports progress.
/// Each rayon worker reuses a single aligned read buffer across all chunks it processes.
fn read_records(
    volume: &File,
    chunks: &[Chunk],
    record: usize,
    align: usize,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<Vec<Parsed>, String> {
    let (files, bytes) = (AtomicU64::new(0), AtomicU64::new(0));
    let (files, bytes) = (&files, &bytes);
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let per_chunk = std::thread::scope(|s| {
        let worker = s.spawn(move || {
            let _done = done_tx;
            chunks
                .par_iter()
                .map_init(Vec::<u8>::new, |storage, chunk| {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(Vec::new());
                    }
                    let recs = read_chunk(volume, chunk, record, align, storage)?;
                    let (mut f, mut b) = (0u64, 0u64);
                    for r in &recs {
                        match r {
                            Parsed::Base(r) => {
                                f += u64::from(!r.is_dir);
                                b = b.saturating_add(r.allocated);
                            }
                            Parsed::Extension(e) => {
                                b = b.saturating_add(e.data.map_or(0, |(a, _)| a)).saturating_add(e.named_allocated);
                            }
                        }
                    }
                    files.fetch_add(f, Ordering::Relaxed);
                    bytes.fetch_add(b, Ordering::Relaxed);
                    Ok(recs)
                })
                .collect::<Result<Vec<Vec<Parsed>>, String>>()
        });
        while let Err(RecvTimeoutError::Timeout) = done_rx.recv_timeout(PROGRESS_EVERY) {
            on_progress(files.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed));
        }
        on_progress(files.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed));
        worker.join().unwrap()
    })?;
    let total: usize = per_chunk.iter().map(Vec::len).sum();
    let mut flat = Vec::with_capacity(total);
    for chunk in per_chunk {
        flat.extend(chunk);
    }
    Ok(flat)
}

/// Reads one chunk into an `align`-aligned slice of `storage` and parses its records, numbered by MFT position.
fn read_chunk(
    volume: &File,
    chunk: &Chunk,
    record: usize,
    align: usize,
    storage: &mut Vec<u8>,
) -> Result<Vec<Parsed>, String> {
    let len: usize = chunk.pieces.iter().map(|p| p.len as usize).sum();
    let needed = len + align;
    if storage.len() < needed {
        storage.resize(needed, 0);
    }
    let start = storage.as_ptr().align_offset(align);
    let buf = &mut storage[start..start + len];
    let mut at = 0;
    for piece in &chunk.pieces {
        let dest = &mut buf[at..at + piece.len as usize];
        if let Some(offset) = piece.offset {
            match volume.seek_read(dest, offset) {
                Ok(n) if n == dest.len() => {}
                Ok(n) => return Err(format!("short MFT read at volume byte {offset}: {n} of {} bytes", dest.len())),
                Err(e) => return Err(format!("MFT read at volume byte {offset} failed ({e})")),
            }
        } else {
            dest.fill(0);
        }
        at += piece.len as usize;
    }
    let mut out = Vec::with_capacity(len / record / 2);
    for (rec, index) in buf.chunks_exact_mut(record).zip(chunk.first_record..) {
        if let Some(parsed) = parse_any(rec, index) {
            out.push(parsed);
        }
    }
    Ok(out)
}

/// The target as `walk` names it: `subtree` via [`display_root_name`], or `X:` for the whole volume.
fn root_name(letter: char, subtree: Option<&Path>) -> String {
    match subtree {
        Some(path) => display_root_name(path),
        None => format!("{}:", letter.to_ascii_uppercase()),
    }
}

/// Folds all extension records into their base records:
/// - unnamed `$DATA` (VCN 0) if the base had none (`!has_unnamed_data`),
/// - named `$DATA` streams' `named_allocated`,
/// - name-surrogate `$REPARSE_POINT` flag (`is_reparse`),
/// - all non-DOS `$FILE_NAME` links (upgrading a nameless or DOS-only base and appending extra hard links),
///   with `dos_name` as fallback only when no non-DOS name exists anywhere.
fn merge_extensions(parsed: Vec<Parsed>) -> Vec<MftRecord> {
    let mut records = Vec::with_capacity(parsed.len());
    let mut extensions: HashMap<u64, Extension> = HashMap::new();
    for p in parsed {
        match p {
            Parsed::Base(r) => records.push(r),
            Parsed::Extension(e) => {
                let merged = extensions.entry(e.base).or_default();
                merged.data = merged.data.or(e.data);
                merged.named_allocated = merged.named_allocated.saturating_add(e.named_allocated);
                merged.is_reparse |= e.is_reparse;
                merged.names.extend(e.names);
                if merged.dos_name.is_none() {
                    merged.dos_name = e.dos_name;
                }
            }
        }
    }
    records.retain_mut(|r| {
        if let Some(e) = extensions.get_mut(&r.index) {
            r.is_reparse |= e.is_reparse;
            if !r.is_dir {
                if !r.has_unnamed_data {
                    if let Some((allocated, logical)) = e.data {
                        let Some(total) = r.allocated.checked_add(allocated) else { return false };
                        r.allocated = total;
                        r.logical = logical;
                        r.has_unnamed_data = true;
                    }
                }
                if e.named_allocated > 0 {
                    let Some(total) = r.allocated.checked_add(e.named_allocated) else { return false };
                    r.allocated = total;
                }
            }
            for (parent, name) in e.names.drain(..) {
                if !r.has_non_dos_name {
                    r.parent = parent;
                    r.name = name;
                    r.has_non_dos_name = true;
                } else {
                    r.extra_links.push((parent, name));
                }
            }
            if r.name.is_empty() {
                if let Some((parent, name)) = e.dos_name.take() {
                    r.parent = parent;
                    r.name = name;
                }
            }
        }
        !r.name.is_empty()
    });
    records
}

/// Rebuilds the folder tree from parsed records, with its root named `root_name`.
/// Duplicate record indices are dropped at the boundary so the parent graph strictly satisfies
/// in-degree <= 1 (guaranteeing termination and no duplicate additions).
pub fn build_tree(records: Vec<MftRecord>, root_name: &str, folder: &[String]) -> Result<Tree, String> {
    let mut seen_indices = HashSet::with_capacity(records.len());
    let mut kept: Vec<MftRecord> = records
        .into_iter()
        .filter(|r| r.index >= FIRST_USER_RECORD && !r.is_reparse && seen_indices.insert(r.index))
        .collect();
    // Sort compact `(parent, idx)` pairs (16 bytes) instead of moving 100+ byte `MftRecord`s.
    let mut by_parent: Vec<(u64, u32)> = kept
        .iter()
        .enumerate()
        .map(|(i, r)| (r.parent, i as u32))
        .collect();
    by_parent.sort_unstable_by_key(|&(parent, _)| parent);
    let children_of = |parent: u64| {
        let lo = by_parent.partition_point(|&(p, _)| p < parent);
        let hi = by_parent.partition_point(|&(p, _)| p <= parent);
        &by_parent[lo..hi]
    };

    let mut start = ROOT_RECORD;
    for name in folder {
        start = children_of(start)
            .iter()
            .map(|&(_, idx)| &kept[idx as usize])
            .find(|r| r.is_dir && r.name == *name)
            .ok_or_else(|| format!("folder {} not found in the MFT", folder.join("\\")))?
            .index;
    }
    let est_cap = if folder.is_empty() { kept.len() + 1 } else { 256 };
    let mut builder = TreeBuilder::with_capacity(root_name, est_cap);
    let mut stack = vec![(start, builder.root())];
    // Folders in the kept subtree, for hard links whose first name lies outside it (subtree scans only).
    let mut dirs: HashMap<u64, DirId> = HashMap::new();
    while let Some((index, dir_id)) = stack.pop() {
        if !folder.is_empty() {
            dirs.insert(index, dir_id);
        }
        for &(_, rec_idx) in children_of(index) {
            let r = &mut kept[rec_idx as usize];
            let name = std::mem::take(&mut r.name);
            if r.is_dir {
                let id = builder.add_dir_owned(dir_id, name);
                stack.push((r.index, id));
            } else {
                builder.add_file_owned(dir_id, name, r.allocated, r.logical);
            }
        }
    }
    // A file is added once: under its first name when that is in the subtree, else under its first link that is.
    if !folder.is_empty() {
        for r in &mut kept {
            if !r.is_dir && !r.extra_links.is_empty() && !dirs.contains_key(&r.parent) {
                if let Some((dir_id, name)) =
                    r.extra_links.iter_mut().find_map(|(p, name)| Some((*dirs.get(p)?, std::mem::take(name))))
                {
                    builder.add_file_owned(dir_id, name, r.allocated, r.logical);
                }
            }
        }
    }
    Ok(builder.finish())
}

/// Decodes and validates a `RETRIEVAL_POINTERS_BUFFER`: extent count (u32) @0, starting VCN (i64) @8, then
/// (next VCN, LCN) i64 pairs from @16. Enforces `vcn == expected_start_vcn` and strict monotonicity (`next_vcn > vcn`).
fn parse_retrieval_pointers(buf: &[u8], expected_start_vcn: u64) -> Option<Vec<Extent>> {
    let i64_at = |off: usize| Some(i64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?));
    let count = u32::from_le_bytes(buf.get(0..4)?.try_into().ok()?) as usize;
    let mut vcn = u64::try_from(i64_at(8)?).ok()?;
    if vcn != expected_start_vcn {
        return None;
    }
    let mut extents = Vec::with_capacity(count.min(buf.len() / 16));
    for i in 0..count {
        let next_vcn = u64::try_from(i64_at(16 + 16 * i)?).ok()?;
        let lcn = i64_at(24 + 16 * i)?;
        if next_vcn <= vcn {
            return None;
        }
        extents.push(Extent { vcn, lcn: (lcn >= 0).then_some(lcn as u64), clusters: next_vcn - vcn });
        vcn = next_vcn;
    }
    Some(extents)
}

/// Splits the `$MFT` stream, cut to `valid` bytes and to whole `record`s, into reads of at most `chunk` bytes
/// (a multiple of `record`). `extents` must be contiguous in VCN order.
fn plan_chunks(extents: &[Extent], cluster: u64, record: u64, valid: u64, chunk: u64) -> Vec<Chunk> {
    let covered = extents.last().map_or(0, |e| (e.vcn + e.clusters).saturating_mul(cluster));
    let total = valid.min(covered) / record * record;
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < total {
        let end = (start + chunk).min(total);
        let pieces = extents
            .iter()
            .filter_map(|e| {
                let (run_start, run_end) = (e.vcn * cluster, (e.vcn + e.clusters) * cluster);
                let (from, to) = (start.max(run_start), end.min(run_end));
                (from < to).then(|| Piece { offset: e.lcn.map(|lcn| lcn * cluster + (from - run_start)), len: to - from })
            })
            .collect();
        chunks.push(Chunk { first_record: start / record, pieces });
        start = end;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::walk::walk;
    use std::fs;
    use std::process::Command;

    fn rec(index: u64, parent: u64, name: &str, is_dir: bool, size: u64) -> MftRecord {
        MftRecord {
            index,
            parent,
            name: name.to_string(),
            has_non_dos_name: !name.is_empty(),
            is_dir,
            has_unnamed_data: !is_dir && size > 0,
            allocated: size,
            logical: size / 2,
            is_reparse: false,
            extra_links: Vec::new(),
        }
    }

    fn link(index: u64, parent: u64, name: &str, is_dir: bool) -> MftRecord {
        MftRecord { is_reparse: true, ..rec(index, parent, name, is_dir, 0) }
    }

    fn paths(t: &Tree) -> Vec<String> {
        let mut p: Vec<String> = t.ids().map(|id| t.path(id)).collect();
        p.sort();
        p
    }

    fn comps(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn whole_volume_root_is_named_after_drive() {
        let recs = vec![rec(30, 5, "a", true, 0), rec(31, 30, "f.txt", false, 4096)];
        let t = build_tree(recs, "C:", &[]).unwrap();
        assert_eq!(paths(&t), ["C:", "C:\\a", "C:\\a\\f.txt"]);
        let root = t.dir(t.root());
        assert_eq!((root.size, root.logical), (4096, 2048));
    }

    #[test]
    fn orphans_and_duplicate_indices_are_dropped_without_looping() {
        let recs = vec![
            rec(30, 5, "kept.bin", false, 1),
            rec(40, 999, "lost.bin", false, 1),
            rec(41, 998, "gone", true, 0),
            rec(42, 41, "under_gone.bin", false, 1),
            rec(50, 51, "cycle_a", true, 0),
            rec(51, 50, "cycle_b", true, 0),
            // Adversarial duplicate index attempting a self-cycle reachable from root:
            rec(60, 5, "dup_dir", true, 0),
            rec(60, 60, "dup_self", true, 0),
        ];
        let t = build_tree(recs, "C:", &[]).unwrap();
        assert_eq!(paths(&t), ["C:", "C:\\dup_dir", "C:\\kept.bin"]);
    }

    #[test]
    fn zero_cluster_or_negative_valid_data_len_rejected_by_geometry() {
        let mut data = NTFS_VOLUME_DATA_BUFFER {
            BytesPerSector: 512,
            BytesPerCluster: 0,
            BytesPerFileRecordSegment: 1024,
            MftValidDataLength: 4096,
            ..Default::default()
        };
        assert!(NtfsGeometry::from_volume_data(&data, 'C').is_err());

        data.BytesPerCluster = 4096;
        data.MftValidDataLength = -1;
        assert!(NtfsGeometry::from_volume_data(&data, 'C').is_err());

        data.MftValidDataLength = 4096;
        assert!(NtfsGeometry::from_volume_data(&data, 'C').is_ok());
    }

    #[test]
    fn metafiles_are_skipped() {
        let recs = vec![
            rec(0, 5, "$MFT", false, 1 << 20),
            rec(5, 5, ".", true, 0),
            rec(11, 5, "$Extend", true, 0),
            rec(25, 11, "$Quota", false, 7),
            rec(30, 5, "user.txt", false, 3),
        ];
        let t = build_tree(recs, "C:", &[]).unwrap();
        assert_eq!(paths(&t), ["C:", "C:\\user.txt"]);
        assert_eq!(t.dir(t.root()).size, 3);
    }

    #[test]
    fn links_are_not_descended() {
        let recs = vec![
            link(30, 5, "junction", true),
            rec(31, 30, "inside.bin", false, 9),
            link(32, 5, "symlink.txt", false),
            rec(33, 5, "real.bin", false, 4),
        ];
        let t = build_tree(recs, "C:", &[]).unwrap();
        assert_eq!(paths(&t), ["C:", "C:\\real.bin"]);
    }

    #[test]
    fn subtree_reroots_at_folder_and_keeps_only_descendants() {
        let recs = vec![
            rec(30, 5, "Users", true, 0),
            rec(31, 30, "me", true, 0),
            rec(32, 31, "a.bin", false, 100),
            rec(33, 31, "docs", true, 0),
            rec(34, 33, "b.bin", false, 50),
            rec(35, 30, "outside.bin", false, 999),
            rec(36, 5, "top.bin", false, 999),
        ];
        let t = build_tree(recs, r"C:\Users\me", &comps(&["Users", "me"])).unwrap();
        assert_eq!(paths(&t), [r"C:\Users\me", r"C:\Users\me\a.bin", r"C:\Users\me\docs", r"C:\Users\me\docs\b.bin"]);
        assert_eq!(t.dir(t.root()).size, 150);
    }

    #[test]
    fn subtree_keeps_hard_link_whose_first_name_is_outside() {
        let mut linked = rec(40, 36, "shared.dll", false, 64);
        linked.extra_links = vec![(37, "elsewhere.dll".into()), (33, "shared.dll".into())];
        let recs = vec![
            rec(30, 5, "Users", true, 0),
            rec(31, 30, "me", true, 0),
            rec(33, 31, "docs", true, 0),
            rec(36, 5, "Windows", true, 0),
            rec(37, 5, "Other", true, 0),
            linked,
        ];
        let t = build_tree(recs.clone(), r"C:\Users\me", &comps(&["Users", "me"])).unwrap();
        assert_eq!(paths(&t), [r"C:\Users\me", r"C:\Users\me\docs", r"C:\Users\me\docs\shared.dll"]);
        assert_eq!(t.dir(t.root()).size, 64);

        let whole = build_tree(recs, "C:", &[]).unwrap();
        assert_eq!(whole.nodes().iter().filter(|n| !n.is_dir()).count(), 1);
        assert!(paths(&whole).contains(&r"C:\Windows\shared.dll".to_string()));
    }

    #[test]
    fn unreachable_subtree_is_err() {
        let recs = vec![
            rec(36, 5, "top.bin", false, 1),
            rec(40, 999, "lost", true, 0),
            rec(41, 40, "x", true, 0),
            link(42, 5, "junction", true),
        ];
        for path in [&["nope"][..], &["lost", "x"], &["top.bin"], &["junction"]] {
            assert!(build_tree(recs.clone(), "C:", &comps(path)).is_err(), "{path:?}");
        }
    }

    #[test]
    fn deep_chain_does_not_overflow_stack() {
        const DEPTH: u64 = 100_000;
        let mut recs: Vec<MftRecord> =
            (0..DEPTH).map(|i| rec(24 + i, if i == 0 { 5 } else { 23 + i }, "d", true, 0)).collect();
        recs.push(rec(24 + DEPTH, 23 + DEPTH, "leaf.bin", false, 8));
        let t = build_tree(recs, "C:", &[]).unwrap();
        assert_eq!(t.len() as u64, DEPTH + 2);
        assert_eq!(t.dir(t.root()).size, 8);
    }

    #[test]
    fn non_bmp_and_long_names_survive() {
        let long = "x".repeat(255);
        let recs = vec![rec(30, 5, "\u{10348}.txt", false, 1), rec(31, 5, &long, false, 1)];
        let t = build_tree(recs, "C:", &[]).unwrap();
        assert!(t.nodes().iter().any(|n| n.name == "\u{10348}.txt"));
        assert!(t.nodes().iter().any(|n| n.name == long));
    }

    fn ext(base: u64, data: Option<(u64, u64)>, name: Option<(u64, &str)>) -> Parsed {
        Parsed::Extension(Extension {
            base,
            data,
            names: name.map(|(p, n)| (p, n.to_string())).into_iter().collect(),
            ..Default::default()
        })
    }

    #[test]
    fn extension_data_fills_a_base_without_data() {
        let parsed = vec![
            Parsed::Base(rec(30, 5, "vm.vhdx", false, 0)),
            ext(30, Some((1 << 30, 1_000_000_000)), None),
            Parsed::Base(rec(31, 5, "own.bin", false, 4096)),
            ext(31, Some((999, 999)), None),
            Parsed::Base(MftRecord { has_unnamed_data: false, logical: 0, ..rec(32, 5, "ads.bin", false, 512) }),
            ext(32, Some((8192, 5000)), None),
        ];
        let t = build_tree(merge_extensions(parsed), "C:", &[]).unwrap();
        let root = t.dir(t.root());
        assert_eq!((root.size, root.logical), ((1 << 30) + 4096 + 512 + 8192, 1_000_000_000 + 2048 + 5000));
    }

    #[test]
    fn extension_merges_spilled_reparse_hard_links_and_named_streams() {
        let parsed = vec![
            Parsed::Base(rec(30, 5, "dir", true, 0)),
            // Spilled reparse point on a junction directory: must be filtered out!
            Parsed::Base(rec(31, 5, "junc", true, 0)),
            Parsed::Extension(Extension { base: 31, is_reparse: true, ..Default::default() }),
            // Spilled hard link + named stream on a file whose base name is outside `dir`:
            Parsed::Base(rec(32, 5, "outside.bin", false, 100)),
            Parsed::Extension(Extension {
                base: 32,
                named_allocated: 50,
                names: vec![(30, "inside.bin".into())],
                ..Default::default()
            }),
        ];
        let merged = merge_extensions(parsed);
        let t = build_tree(merged, r"C:\dir", &comps(&["dir"])).unwrap();
        assert_eq!(paths(&t), [r"C:\dir", r"C:\dir\inside.bin"]);
        assert_eq!(t.dir(t.root()).size, 150);
    }

    #[test]
    fn extension_name_keeps_a_nameless_base_and_its_subtree() {
        let parsed = vec![
            Parsed::Base(rec(30, 0, "", true, 0)),
            ext(30, None, Some((5, "big dir"))),
            Parsed::Base(rec(31, 30, "inside.bin", false, 8)),
            Parsed::Base(rec(32, 0, "", false, 1)),
            ext(77, Some((5, 5)), Some((5, "orphan"))),
        ];
        let t = build_tree(merge_extensions(parsed), "C:", &[]).unwrap();
        assert_eq!(paths(&t), ["C:", r"C:\big dir", r"C:\big dir\inside.bin"]);
    }

    fn pointers(starting_vcn: i64, extents: &[(i64, i64)]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(extents.len() as u32).to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&starting_vcn.to_le_bytes());
        for (next_vcn, lcn) in extents {
            b.extend_from_slice(&next_vcn.to_le_bytes());
            b.extend_from_slice(&lcn.to_le_bytes());
        }
        b
    }

    #[test]
    fn retrieval_pointers_decode_and_reject_malformed_vcns() {
        let got = parse_retrieval_pointers(&pointers(0, &[(2, 100), (5, -1)]), 0).unwrap();
        assert_eq!(got, [Extent { vcn: 0, lcn: Some(100), clusters: 2 }, Extent { vcn: 2, lcn: None, clusters: 3 }]);
        let got = parse_retrieval_pointers(&pointers(7, &[(9, 50)]), 7).unwrap();
        assert_eq!(got, [Extent { vcn: 7, lcn: Some(50), clusters: 2 }]);
        // Non-advancing VCN, backwards VCN, negative VCN, and mismatched starting VCN must all be rejected.
        assert_eq!(parse_retrieval_pointers(&pointers(0, &[(0, 100)]), 0), None);
        assert_eq!(parse_retrieval_pointers(&pointers(5, &[(3, 100)]), 5), None);
        assert_eq!(parse_retrieval_pointers(&pointers(-1, &[(2, 100)]), 0), None);
        assert_eq!(parse_retrieval_pointers(&pointers(1, &[(2, 100)]), 0), None);
        let mut short = pointers(0, &[(2, 100)]);
        short.truncate(20);
        assert_eq!(parse_retrieval_pointers(&short, 0), None);
    }

    #[test]
    fn retrieval_pointers_layout_matches_windows_struct() {
        use std::mem::{offset_of, size_of};
        use windows::Win32::System::Ioctl::{RETRIEVAL_POINTERS_BUFFER, RETRIEVAL_POINTERS_BUFFER_0};
        assert_eq!(offset_of!(RETRIEVAL_POINTERS_BUFFER, StartingVcn), 8);
        assert_eq!(offset_of!(RETRIEVAL_POINTERS_BUFFER, Extents), 16);
        assert_eq!(size_of::<RETRIEVAL_POINTERS_BUFFER_0>(), 16);
    }

    #[test]
    fn chunks_number_records_by_mft_position_across_fragments() {
        let extents = [Extent { vcn: 0, lcn: Some(100), clusters: 2 }, Extent { vcn: 2, lcn: Some(500), clusters: 3 }];
        let got = plan_chunks(&extents, 4096, 1024, 20480, 12288);
        assert_eq!(
            got,
            [
                Chunk {
                    first_record: 0,
                    pieces: vec![Piece { offset: Some(409_600), len: 8192 }, Piece { offset: Some(2_048_000), len: 4096 }],
                },
                Chunk { first_record: 12, pieces: vec![Piece { offset: Some(2_052_096), len: 8192 }] },
            ]
        );
    }

    #[test]
    fn chunks_stop_at_valid_length_and_extent_end() {
        let extents = [Extent { vcn: 0, lcn: Some(1), clusters: 2 }];
        let got = plan_chunks(&extents, 4096, 1024, 5000, 1 << 22);
        assert_eq!(got, [Chunk { first_record: 0, pieces: vec![Piece { offset: Some(4096), len: 4096 }] }]);
        let got = plan_chunks(&extents, 4096, 1024, 1 << 30, 1 << 22);
        assert_eq!(got, [Chunk { first_record: 0, pieces: vec![Piece { offset: Some(4096), len: 8192 }] }]);
    }

    #[test]
    fn record_straddling_small_clusters_is_stitched_from_two_pieces() {
        let extents = [
            Extent { vcn: 0, lcn: Some(10), clusters: 3 },
            Extent { vcn: 3, lcn: None, clusters: 1 },
            Extent { vcn: 4, lcn: Some(90), clusters: 2 },
        ];
        let got = plan_chunks(&extents, 512, 1024, 3072, 4096);
        assert_eq!(
            got,
            [Chunk {
                first_record: 0,
                pieces: vec![
                    Piece { offset: Some(5120), len: 1536 },
                    Piece { offset: None, len: 512 },
                    Piece { offset: Some(46_080), len: 1024 },
                ],
            }]
        );
    }

    #[test]
    fn root_name_is_target_as_given_like_walk() {
        assert_eq!(root_name('c', None), "C:");
        assert_eq!(root_name('C', Some(Path::new(r"C:\"))), "C:");
        assert_eq!(root_name('C', Some(Path::new(r"C:\Users\ADMIN~1\inner\"))), r"C:\Users\ADMIN~1\inner");
        assert_eq!(root_name('C', Some(Path::new(r"\\?\C:\Users\me"))), r"C:\Users\me");
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(root_name('C', Some(Path::new("rel"))), cwd.join("rel").to_string_lossy());
    }

    #[test]
    fn missing_volume_is_err_not_panic() {
        let letter = ('D'..='Z').find(|l| !Path::new(&format!("{l}:\\")).exists()).expect("a free drive letter");
        let result = scan_volume(letter, None, &AtomicBool::new(false), &mut |_, _| {});
        assert!(result.is_err());
    }

    fn ok(cmd: &mut Command) {
        let status = cmd.output().unwrap().status;
        assert!(status.success(), "{cmd:?} failed");
    }

    fn flush_volume() {
        OpenOptions::new().read(true).write(true).share_mode(SHARE_ALL).open(r"\\.\C:").unwrap().sync_all().unwrap();
    }

    fn totals(t: &Tree) -> (u64, u64, usize) {
        let root = t.dir(t.root());
        (root.size, root.logical, t.nodes().iter().filter(|n| !n.is_dir()).count())
    }

    #[test]
    #[ignore = "needs an elevated shell"]
    fn mft_matches_walk_on_same_folder() {
        let base = tempfile::tempdir().unwrap();
        let scanned = base.path().join("scanned");
        let d = scanned.as_path();
        fs::create_dir(d).unwrap();
        assert!(d.starts_with("C:\\"), "temp dir {} is not on C:", d.display());
        fs::write(d.join("empty.bin"), b"").unwrap();
        fs::write(d.join("resident.txt"), b"small enough to live in the MFT record").unwrap();
        fs::write(d.join("mid.bin"), vec![1u8; 5000]).unwrap();
        fs::write(d.join("big.bin"), vec![2u8; 3 << 20]).unwrap();
        fs::create_dir(d.join("sub")).unwrap();
        fs::write(d.join("sub").join("inner.bin"), vec![3u8; 70_000]).unwrap();
        fs::hard_link(d.join("mid.bin"), d.join("sub").join("mid_link.bin")).unwrap();
        ok(Command::new("cmd").args(["/C", "mklink", "/J"]).arg(d.join("junction")).arg(d.join("sub")));
        let sparse = d.join("sparse.bin");
        fs::write(&sparse, b"sparse head").unwrap();
        ok(Command::new("fsutil").args(["sparse", "setflag"]).arg(&sparse));
        ok(Command::new("fsutil").args(["file", "seteof"]).arg(&sparse).arg("10485760"));
        let compressed = d.join("compressed.txt");
        fs::write(&compressed, b"dirstat ".repeat(256 * 1024)).unwrap();
        ok(Command::new("compact").arg("/c").arg(&compressed));
        let outside = base.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("original.bin"), vec![4u8; 20_000]).unwrap();
        fs::hard_link(outside.join("original.bin"), d.join("linked_from_outside.bin")).unwrap();
        let wof = d.join("wof.txt");
        fs::write(&wof, b"dirstat wof ".repeat(32 * 1024)).unwrap();
        let wof_ok = Command::new("compact").args(["/c", "/exe:xpress8k"]).arg(&wof).output().is_ok_and(|o| o.status.success());
        if !wof_ok {
            println!("note: compact /exe:xpress8k failed, so the WOF file is uncompressed in this run");
        }
        flush_volume();

        let (walked, skipped) = walk(d, &AtomicBool::new(false), &mut |_, _| {});
        let scanned = scan_volume('C', Some(d), &AtomicBool::new(false), &mut |_, _| {}).unwrap();

        assert_eq!(skipped, 0);
        assert_eq!(totals(&scanned), totals(&walked), "(size, logical, files): MFT vs walk");
    }

    #[test]
    #[ignore = "needs an elevated shell"]
    fn subtree_reroots_at_folder() {
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("inner");
        fs::create_dir(&inner).unwrap();
        fs::write(inner.join("kept.bin"), b"k").unwrap();
        fs::write(dir.path().join("outside.bin"), b"o").unwrap();
        flush_volume();

        let t = scan_volume('C', Some(&inner), &AtomicBool::new(false), &mut |_, _| {}).unwrap();

        let want = inner.to_string_lossy().into_owned();
        assert_eq!(t.dir(t.root()).name, want);
        assert_eq!(paths(&t), [want.clone(), format!(r"{want}\kept.bin")]);
    }
}
