//! High-throughput iterative parallel directory walk: the fallback scanner used when the MFT cannot be read.
//!
//! Uses `FindFirstFileExW` with `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH` (64 KiB directory fetch buffer,
//! zero 8.3 short-name lookups, inline `dwReserved0` reparse-tag filtering), flat rayon work-stealing waves
//! (zero recursion, zero stack overflow), and thread-local reusable `FileStreamInfo` buffers.

use crate::model::{DirId, Tree, TreeBuilder};
use crate::scan::display_root_name;
use rayon::prelude::*;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_MORE_DATA, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    FileStandardInfo, FileStreamInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, GetDiskFreeSpaceW, GetFileInformationByHandle, GetFileInformationByHandleEx, GetVolumeInformationW,
    GetVolumePathNameW, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_STREAM_INFO,
    FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// RAII guard for a `FindFirstFileExW` search handle.
struct FindHandle(HANDLE);

impl Drop for FindHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = FindClose(self.0);
        }
    }
}

struct StatedFile {
    parent: DirId,
    name: String,
    size: u64,
    logical: u64,
}

enum RawEntry {
    Dir { parent: DirId, name: String, path: PathBuf },
    File { parent: DirId, name: String, path: PathBuf },
}

/// Scans `root` with an iterative parallel directory walk. Calls `on_progress` with running file and
/// allocated-byte totals. Returns the tree and the number of entries that could not be read.
pub fn walk(root: &Path, cancel: &AtomicBool, on_progress: &mut dyn FnMut(u64, u64)) -> (Tree, u64) {
    let name = root_name(root);
    let scan_root = verbatim(root);
    let ctx = Ctx { cancel, seen: Mutex::new(HashSet::new()), ntfs_cluster: ntfs_cluster(&scan_root) };

    let mut builder = TreeBuilder::with_capacity(&name, 256);
    let mut frontier: Vec<(DirId, PathBuf)> = vec![(builder.root(), scan_root)];
    let mut skipped = 0u64;
    let (mut files, mut bytes) = (0u64, 0u64);

    while !frontier.is_empty() && !cancel.load(Ordering::Relaxed) {
        // Phase 1: Enumerate all directories in the current wave in parallel using `FindFirstFileExW`.
        let enumerated: Vec<(Vec<RawEntry>, u64)> = frontier
            .into_par_iter()
            .map(|(dir_id, dir_path)| {
                if ctx.cancel.load(Ordering::Relaxed) {
                    return (Vec::new(), 0);
                }
                enumerate_dir(dir_id, &dir_path)
            })
            .collect();

        let mut next_frontier = Vec::new();
        let mut pending_files = Vec::new();
        for (entries, dir_skipped) in enumerated {
            skipped += dir_skipped;
            for entry in entries {
                match entry {
                    RawEntry::Dir { parent, name, path } => {
                        let child_id = builder.add_dir_owned(parent, name);
                        next_frontier.push((child_id, path));
                    }
                    RawEntry::File { parent, name, path } => {
                        pending_files.push((parent, name, path));
                    }
                }
            }
        }

        // Phase 2: Stat all discovered files in one flat parallel batch, reusing a per-thread stream buffer.
        if !pending_files.is_empty() && !cancel.load(Ordering::Relaxed) {
            let stated: Vec<(Option<StatedFile>, u64)> = pending_files
                .into_par_iter()
                .map_init(|| vec![0u64; 128], |stream_buf, (parent, name, path)| {
                    if ctx.cancel.load(Ordering::Relaxed) {
                        return (None, 0);
                    }
                    let Some(info) = file_info(&path, ctx.ntfs_cluster, stream_buf) else {
                        return (None, 1);
                    };
                    if info.links > 1 && !ctx.seen.lock().unwrap().insert((info.volume, info.index)) {
                        return (None, 0);
                    }
                    (Some(StatedFile { parent, name, size: info.allocated, logical: info.logical }), 0)
                })
                .collect();

            for (item, err) in stated {
                skipped += err;
                if let Some(StatedFile { parent, name, size, logical }) = item {
                    builder.add_file_owned(parent, name, size, logical);
                    files += 1;
                    bytes = bytes.saturating_add(size);
                }
            }
        }

        on_progress(files, bytes);
        frontier = next_frontier;
    }

    (builder.finish(), skipped)
}

/// Enumerates one directory via `FindFirstFileExW` (`FindExInfoBasic | FIND_FIRST_EX_LARGE_FETCH`).
/// Reads `dwReserved0` directly for reparse points so symlinks & junctions are skipped with zero extra syscalls.
fn enumerate_dir(dir_id: DirId, dir_path: &Path) -> (Vec<RawEntry>, u64) {
    let mut pattern: Vec<u16> = dir_path.as_os_str().encode_wide().collect();
    if pattern.last() != Some(&(b'\\' as u16)) {
        pattern.push(b'\\' as u16);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let Ok(handle) = handle else {
        return (Vec::new(), 1);
    };
    if handle == INVALID_HANDLE_VALUE {
        return (Vec::new(), 1);
    }
    let _guard = FindHandle(handle);

    let mut out = Vec::new();
    loop {
        let name_len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
        let units = &data.cFileName[..name_len];
        let is_dot = (name_len == 1 && units[0] == b'.' as u16)
            || (name_len == 2 && units[0] == b'.' as u16 && units[1] == b'.' as u16);
        if !is_dot {
            let attrs = data.dwFileAttributes;
            let is_link = attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && is_name_surrogate(data.dwReserved0);
            if !is_link {
                let name = String::from_utf16_lossy(units);
                let path = dir_path.join(&name);
                if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                    out.push(RawEntry::Dir { parent: dir_id, name, path });
                } else {
                    out.push(RawEntry::File { parent: dir_id, name, path });
                }
            }
        }
        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            break;
        }
    }
    (out, 0)
}

/// The root named consistently with MFT mode (absolute, without `\\?\` or trailing `\`).
fn root_name(root: &Path) -> String {
    display_root_name(root)
}

/// Long-path form of the absolute path, so paths past MAX_PATH resolve.
fn verbatim(root: &Path) -> PathBuf {
    let absolute = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let text = absolute.as_os_str().to_string_lossy();
    if text.starts_with(r"\\?\") {
        return absolute;
    }
    let mut path = OsString::from(r"\\?\");
    match text.strip_prefix(r"\\") {
        Some(unc) => {
            path.push(r"UNC\");
            path.push(unc);
        }
        None => path.push(absolute.as_os_str()),
    }
    PathBuf::from(path)
}

struct Ctx<'a> {
    cancel: &'a AtomicBool,
    /// (volume serial, file index) of hard-linked files already counted.
    seen: Mutex<HashSet<(u32, u64)>>,
    /// Cluster size when the walked volume is NTFS.
    ntfs_cluster: Option<u64>,
}

/// Cluster size of the volume holding `root` when it is NTFS; `None` for other filesystems or when unreadable.
fn ntfs_cluster(root: &Path) -> Option<u64> {
    let root_h = HSTRING::from(root);
    let mut volume = vec![0u16; root_h.len().max(261) + 2];
    unsafe { GetVolumePathNameW(&root_h, &mut volume) }.ok()?;
    let volume = PCWSTR(volume.as_ptr());
    let mut fs_name = [0u16; 32];
    unsafe { GetVolumeInformationW(volume, None, None, None, None, Some(&mut fs_name)) }.ok()?;
    if String::from_utf16_lossy(&fs_name).trim_end_matches('\0') != "NTFS" {
        return None;
    }
    let (mut sectors, mut bytes) = (0u32, 0u32);
    unsafe { GetDiskFreeSpaceW(volume, Some(&mut sectors), Some(&mut bytes), None, None) }.ok()?;
    Some(u64::from(sectors) * u64::from(bytes)).filter(|&cluster| cluster > 0)
}

/// Size on disk from the allocation NTFS reports.
fn size_on_disk(allocated: u64, ntfs_cluster: Option<u64>) -> u64 {
    if ntfs_cluster.is_some_and(|cluster| !allocated.is_multiple_of(cluster)) {
        0
    } else {
        allocated
    }
}

struct FileInfo {
    allocated: u64,
    logical: u64,
    links: u32,
    volume: u32,
    index: u64,
}

fn open_attributes(path: &Path, flags: u32) -> Option<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .custom_flags(flags)
        .open(path)
        .ok()
}

fn is_name_surrogate(tag: u32) -> bool {
    tag == IO_REPARSE_TAG_SYMLINK || tag == IO_REPARSE_TAG_MOUNT_POINT
}

/// Sums the size on disk of all `$DATA` streams (unnamed + alternate data streams) on `handle` via `FileStreamInfo`,
/// reusing `buf` across files on the same rayon worker thread.
fn all_streams_allocated(handle: HANDLE, ntfs_cluster: Option<u64>, buf: &mut Vec<u64>) -> Option<u64> {
    loop {
        let res = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStreamInfo,
                buf.as_mut_ptr().cast(),
                (buf.len() * size_of::<u64>()) as u32,
            )
        };
        match res {
            Ok(()) => break,
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {
                if buf.len() > (1 << 16) {
                    return None;
                }
                buf.resize(buf.len() * 2, 0);
            }
            Err(_) => return None,
        }
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * size_of::<u64>()) };
    let mut off = 0usize;
    let mut total = 0u64;
    let mut saw_any = false;
    loop {
        if off + size_of::<FILE_STREAM_INFO>() > bytes.len() {
            break;
        }
        let info = unsafe { &*(bytes.as_ptr().add(off).cast::<FILE_STREAM_INFO>()) };
        if info.StreamNameLength == 0 && info.NextEntryOffset == 0 {
            break;
        }
        saw_any = true;
        let alloc = u64::try_from(info.StreamAllocationSize).unwrap_or(0);
        total = total.saturating_add(size_on_disk(alloc, ntfs_cluster));
        if info.NextEntryOffset == 0 {
            break;
        }
        off = off.checked_add(info.NextEntryOffset as usize)?;
    }
    saw_any.then_some(total)
}

fn file_info(path: &Path, ntfs_cluster: Option<u64>, stream_buf: &mut Vec<u64>) -> Option<FileInfo> {
    let file = open_attributes(path, 0)?;
    let handle = HANDLE(file.as_raw_handle());
    let mut by_handle = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(handle, &mut by_handle).ok()?;
    }
    let allocated = all_streams_allocated(handle, ntfs_cluster, stream_buf).or_else(|| {
        let mut std_info = FILE_STANDARD_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStandardInfo,
                (&mut std_info as *mut FILE_STANDARD_INFO).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
            .ok()?;
        }
        Some(size_on_disk(u64::try_from(std_info.AllocationSize).unwrap_or(0), ntfs_cluster))
    })?;
    Some(FileInfo {
        allocated,
        logical: ((by_handle.nFileSizeHigh as u64) << 32) | by_handle.nFileSizeLow as u64,
        links: by_handle.nNumberOfLinks,
        volume: by_handle.dwVolumeSerialNumber,
        index: ((by_handle.nFileIndexHigh as u64) << 32) | by_handle.nFileIndexLow as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NodeId;
    use std::fs;
    use std::process::Command;

    fn scan(dir: &Path) -> (Tree, u64) {
        walk(dir, &AtomicBool::new(false), &mut |_, _| {})
    }

    fn find(tree: &Tree, rel: &str) -> Option<NodeId> {
        let want = format!("{}\\{}", tree.path(tree.root().as_node()), rel);
        tree.ids().find(|&id| tree.path(id) == want)
    }

    fn count_named(tree: &Tree, name: &str) -> usize {
        tree.nodes().iter().filter(|n| n.name == name).count()
    }

    fn user() -> String {
        std::env::var("USERNAME").unwrap()
    }

    struct DenyRead(PathBuf);

    impl DenyRead {
        fn new(dir: &Path) -> Self {
            let status = Command::new("icacls")
                .arg(dir)
                .arg("/deny")
                .arg(format!("{}:(OI)(CI)(R)", user()))
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "icacls /deny failed");
            DenyRead(dir.to_path_buf())
        }
    }

    impl Drop for DenyRead {
        fn drop(&mut self) {
            let _ = Command::new("icacls").arg(&self.0).arg("/remove:d").arg(user()).output();
        }
    }

    #[test]
    fn sizes_match_fixture() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.bin"), vec![7u8; 5000]).unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub").join("small.txt"), b"abc").unwrap();

        let (tree, skipped) = scan(dir.path());

        assert_eq!(skipped, 0);
        assert_eq!(tree.path(tree.root().as_node()), dir.path().to_string_lossy().into_owned());
        let big = tree.node(find(&tree, "big.bin").unwrap());
        assert_eq!(big.logical, 5000);
        assert!(big.size >= 5000 && big.size % 4096 == 0, "allocated size {}", big.size);
        let small = tree.node(find(&tree, "sub\\small.txt").unwrap());
        assert_eq!(small.logical, 3);
        assert_eq!(tree.dir(tree.root()).logical, 5003);
    }

    #[test]
    fn alternate_data_stream_is_counted_in_allocated_size() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ads.txt");
        fs::write(&file, b"tiny").unwrap();
        let ads_path = format!("{}:extra", file.display());
        if fs::write(&ads_path, vec![0xABu8; 8192]).is_ok() {
            let (tree, skipped) = scan(dir.path());
            assert_eq!(skipped, 0);
            let node = tree.node(find(&tree, "ads.txt").unwrap());
            assert_eq!(node.logical, 4);
            assert!(node.size >= 8192, "ADS allocation should be counted, got {}", node.size);
        }
    }

    #[test]
    fn resident_file_takes_no_space_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("resident.txt"), b"small enough to live in the MFT record").unwrap();

        let (tree, _) = scan(dir.path());

        let node = tree.node(find(&tree, "resident.txt").unwrap());
        assert_eq!((node.size, node.logical), (0, 38));
    }

    #[test]
    fn only_ntfs_partial_clusters_count_as_resident() {
        assert_eq!(size_on_disk(40, Some(4096)), 0);
        assert_eq!(size_on_disk(8192, Some(4096)), 8192);
        assert_eq!(size_on_disk(0, Some(4096)), 0);
        assert_eq!(size_on_disk(40, None), 40);
    }

    #[test]
    fn empty_folder_and_zero_byte_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("empty")).unwrap();
        fs::write(dir.path().join("zero.bin"), b"").unwrap();

        let (tree, skipped) = scan(dir.path());
        assert_eq!(skipped, 0);
        let zero = tree.node(find(&tree, "zero.bin").unwrap());
        assert_eq!((zero.size, zero.logical), (0, 0));
        let empty = tree.node(find(&tree, "empty").unwrap());
        assert!(empty.is_dir() && empty.children().is_empty());

        let (empty_root, _) = scan(&dir.path().join("empty"));
        assert!(empty_root.dir(empty_root.root()).children().is_empty());
    }

    #[test]
    fn unreadable_folder_is_skipped_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("hidden.bin"), b"secret").unwrap();
        fs::write(dir.path().join("open.bin"), b"visible").unwrap();
        let _deny = DenyRead::new(&locked);

        let (tree, skipped) = scan(dir.path());

        assert!(skipped >= 1, "skipped = {skipped}");
        assert!(find(&tree, "open.bin").is_some());
        assert!(find(&tree, "locked\\hidden.bin").is_none());
    }

    fn junction(link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "mklink /J failed");
    }

    #[test]
    fn junction_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("f.bin"), b"data").unwrap();
        junction(&dir.path().join("link"), &target);

        let (tree, _) = scan(dir.path());

        assert_eq!(count_named(&tree, "f.bin"), 1);
        assert!(find(&tree, "link").is_none());
    }

    #[test]
    fn junction_to_parent_terminates_and_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("top.bin"), b"t").unwrap();
        let inner = dir.path().join("inner");
        fs::create_dir(&inner).unwrap();
        fs::write(inner.join("deep.bin"), b"d").unwrap();
        junction(&inner.join("up"), dir.path());

        let (tree, _) = scan(dir.path());

        assert_eq!(count_named(&tree, "top.bin"), 1);
        assert_eq!(count_named(&tree, "deep.bin"), 1);
        assert!(find(&tree, "inner\\up").is_none());
    }

    #[test]
    fn only_symlink_and_mount_point_tags_are_skipped() {
        assert!(is_name_surrogate(0xA000_000C));
        assert!(is_name_surrogate(0xA000_0003));
        assert!(!is_name_surrogate(0x9000_001A));
        assert!(!is_name_surrogate(0x8000_0017));
    }

    #[test]
    fn hard_link_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        fs::write(&a, vec![1u8; 1000]).unwrap();
        fs::hard_link(&a, dir.path().join("b.bin")).unwrap();

        let (tree, _) = scan(dir.path());

        let files = tree.nodes().iter().filter(|n| !n.is_dir()).count();
        assert_eq!(files, 1);
        assert_eq!(tree.dir(tree.root()).logical, 1000);
    }

    #[test]
    fn long_and_non_bmp_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for _ in 0..5 {
            deep.push("d".repeat(60));
        }
        fs::create_dir_all(&deep).unwrap();
        assert!(deep.as_os_str().len() > 260);
        fs::write(deep.join("deep.txt"), b"x").unwrap();
        fs::write(dir.path().join("\u{10348}.txt"), b"y").unwrap();

        let (tree, skipped) = scan(dir.path());

        assert_eq!(skipped, 0);
        assert_eq!(count_named(&tree, "deep.txt"), 1);
        assert_eq!(count_named(&tree, "\u{10348}.txt"), 1);
    }

    #[test]
    fn verbatim_handles_drive_unc_and_verbatim_paths() {
        let v = |p: &str| verbatim(Path::new(p)).to_string_lossy().into_owned();
        assert_eq!(v(r"C:\x\y"), r"\\?\C:\x\y");
        assert_eq!(v(r"\\server\share\dir"), r"\\?\UNC\server\share\dir");
        assert_eq!(v(r"\\?\C:\x"), r"\\?\C:\x");
        assert_eq!(v(r"\\?\UNC\server\share"), r"\\?\UNC\server\share");
    }

    #[test]
    fn root_name_drops_verbatim_prefix_and_resolves_relative_paths_like_mft() {
        let n = |p: &str| root_name(Path::new(p));
        assert_eq!(n(r"C:\x\"), r"C:\x");
        assert_eq!(n(r"\\?\C:\x"), r"C:\x");
        assert_eq!(n(r"\\server\share"), r"\\server\share");
        assert_eq!(n(r"\\?\UNC\server\share\"), r"\\server\share");
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(n("rel"), cwd.join("rel").to_string_lossy());
    }

    #[test]
    fn deep_chain_walks_iteratively_without_stack_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let mut cur = verbatim(dir.path());
        for i in 0..120 {
            cur.push(format!("d{i}"));
        }
        fs::create_dir_all(&cur).unwrap();
        fs::write(cur.join("leaf.bin"), vec![1u8; 4096]).unwrap();

        let (tree, skipped) = scan(dir.path());

        assert_eq!(skipped, 0);
        assert_eq!(count_named(&tree, "leaf.bin"), 1);
        assert_eq!(tree.dir(tree.root()).logical, 4096);
    }

    #[test]
    fn cancel_stops_early() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.bin"), b"a").unwrap();
        fs::write(dir.path().join("b.bin"), b"b").unwrap();
        let cancel = AtomicBool::new(false);
        cancel.store(true, Ordering::Relaxed);

        let (tree, _) = walk(dir.path(), &cancel, &mut |_, _| {});

        assert!(tree.dir(tree.root()).children().is_empty());
    }
}
