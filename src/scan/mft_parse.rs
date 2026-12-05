//! NTFS MFT file-record parser. Pure: takes one raw file record, returns the fields the tree needs.
//!
//! All arithmetic on untrusted binary fields is checked; corrupt or overflowing records return `None`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftRecord {
    pub index: u64,
    /// 48-bit parent record number, sequence number stripped.
    pub parent: u64,
    pub name: String,
    /// True when `name` came from a non-DOS namespace (so an extension's non-DOS name can upgrade a DOS-only base).
    pub has_non_dos_name: bool,
    pub is_dir: bool,
    /// True when the unnamed `$DATA` stream (VCN 0) was present in this record.
    pub has_unnamed_data: bool,
    /// Size on disk of every `$DATA` stream, named ones included.
    pub allocated: u64,
    /// Length of the unnamed `$DATA` stream.
    pub logical: u64,
    /// True only when the record has a `$REPARSE_POINT` attribute whose tag is a name-surrogate
    /// (symlink `0xA000000C` or mount point `0xA0000003`). Other reparse tags (cloud placeholders,
    /// WOF, dedup) are false, so those files count as normal files.
    pub is_reparse: bool,
    /// Further hard links as (parent, name), after the one in `parent`/`name`; empty for a single link.
    pub extra_links: Vec<(u64, String)>,
}

const RECORD_SECTOR: usize = 512;
const FLAG_IN_USE: u16 = 0x01;
const FLAG_DIRECTORY: u16 = 0x02;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE_POINT: u32 = 0xC0;
const ATTR_END: u32 = 0xFFFF_FFFF;
const ATTR_HEADER_MIN: usize = 0x18;
const NS_DOS: u8 = 2;
const TAG_SYMLINK: u32 = 0xA000_000C;
const TAG_MOUNT_POINT: u32 = 0xA000_0003;
const PARENT_REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

struct FileName {
    parent: u64,
    namespace: u8,
    name: String,
}

/// Everything an extension record (listed in its base record's `$ATTRIBUTE_LIST`) adds to its base record:
/// unnamed `$DATA` extent at VCN 0, named `$DATA` streams' allocation, name-surrogate `$REPARSE_POINT`,
/// and all `$FILE_NAME` links.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extension {
    /// 48-bit record number of the base record.
    pub base: u64,
    /// (allocated, logical) from the unnamed `$DATA` extent starting at VCN 0, when this record holds it.
    pub data: Option<(u64, u64)>,
    /// Total size on disk of named `$DATA` streams (VCN 0) held in this extension record.
    pub named_allocated: u64,
    /// True if a name-surrogate `$REPARSE_POINT` attribute lives in this extension record.
    pub is_reparse: bool,
    /// All non-DOS `(parent, name)` hard links held in this extension record.
    pub names: Vec<(u64, String)>,
    /// Fallback DOS `(parent, name)` if neither base nor any extension carries a non-DOS name.
    pub dos_name: Option<(u64, String)>,
}

impl Extension {
    fn is_empty(&self) -> bool {
        self.data.is_none()
            && self.named_allocated == 0
            && !self.is_reparse
            && self.names.is_empty()
            && self.dos_name.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// A base record. Its `name` is empty when its `$FILE_NAME` lives only in an extension record.
    Base(MftRecord),
    Extension(Extension),
}

/// Parses one raw file record. `index` is the caller's record number.
/// Returns `None` for unused, extension (non-base), corrupt or nameless records.
pub fn parse_record(buf: &mut [u8], index: u64) -> Option<MftRecord> {
    match parse_any(buf, index)? {
        Parsed::Base(r) if !r.name.is_empty() => Some(r),
        _ => None,
    }
}

/// Parses one raw file record, base or extension. Returns `None` for unused, corrupt, or overflowing records,
/// and for extension records that carry no relevant attributes.
pub fn parse_any(buf: &mut [u8], index: u64) -> Option<Parsed> {
    if buf.get(0..4)? != b"FILE" {
        return None;
    }
    // `flags` sits at 0x16 (never touched by 512-byte sector fixups), so skip fixups on unused records.
    let flags = u16_at(buf, 0x16)?;
    if flags & FLAG_IN_USE == 0 {
        return None;
    }
    apply_fixups(buf)?;
    let buf: &[u8] = buf;
    let base = u64_at(buf, 0x20)? & PARENT_REF_MASK;

    let mut first_non_dos: Option<(u64, String)> = None;
    let mut extra_links: Vec<(u64, String)> = Vec::new();
    let mut dos_name: Option<(u64, String)> = None;
    let mut data = None;
    let mut named_allocated = 0u64;
    let mut is_reparse = false;
    let mut off = u16_at(buf, 0x14)? as usize;
    loop {
        if u32_at(buf, off)? == ATTR_END {
            break;
        }
        let len = u32_at(buf, off + 4)? as usize;
        if len < ATTR_HEADER_MIN {
            return None;
        }
        let attr = buf.get(off..off.checked_add(len)?)?;
        let ty = u32_at(attr, 0)?;
        let non_resident = attr[8] != 0;
        if ty == ATTR_FILE_NAME && !non_resident {
            let fn_attr = parse_file_name(resident_value(attr)?)?;
            if fn_attr.namespace == NS_DOS {
                if dos_name.is_none() {
                    dos_name = Some((fn_attr.parent, fn_attr.name));
                }
            } else if first_non_dos.is_none() {
                first_non_dos = Some((fn_attr.parent, fn_attr.name));
            } else {
                extra_links.push((fn_attr.parent, fn_attr.name));
            }
        } else if ty == ATTR_DATA && (!non_resident || u64_at(attr, 0x10)? == 0) {
            let sizes = data_sizes(attr, non_resident)?;
            if attr[9] != 0 {
                named_allocated = named_allocated.checked_add(sizes.0)?;
            } else if data.is_none() {
                data = Some(sizes);
            }
        } else if ty == ATTR_REPARSE_POINT && !non_resident {
            let tag = u32_at(resident_value(attr)?, 0)?;
            is_reparse |= tag == TAG_SYMLINK || tag == TAG_MOUNT_POINT;
        }
        off += len;
    }

    if base != 0 {
        let mut names = Vec::new();
        if let Some(first) = first_non_dos {
            names.push(first);
            names.extend(extra_links);
        }
        let ext = Extension { base, data, named_allocated, is_reparse, names, dos_name };
        return (!ext.is_empty()).then_some(Parsed::Extension(ext));
    }

    let is_dir = flags & FLAG_DIRECTORY != 0;
    let has_unnamed_data = !is_dir && data.is_some();
    let (allocated, logical) = match (is_dir, data) {
        (false, Some((allocated, logical))) => (allocated.checked_add(named_allocated)?, logical),
        (false, None) => (named_allocated, 0),
        _ => (0, 0),
    };

    let (parent, name, has_non_dos_name) = if let Some((p, n)) = first_non_dos {
        (p, n, true)
    } else if let Some((p, n)) = dos_name {
        (p, n, false)
    } else {
        (0, String::new(), false)
    };

    Some(Parsed::Base(MftRecord {
        index,
        parent,
        name,
        has_non_dos_name,
        is_dir,
        has_unnamed_data,
        allocated,
        logical,
        is_reparse,
        extra_links,
    }))
}

/// Undoes the update-sequence protection: checks each sector's last two bytes against the
/// sequence number, then restores the original bytes from the array. Checks all before writing.
/// Uses a stack array for records up to 4 KiB (zero heap allocations).
fn apply_fixups(buf: &mut [u8]) -> Option<()> {
    let usa_off = u16_at(buf, 4)? as usize;
    let usa_count = u16_at(buf, 6)? as usize;
    if usa_count < 2 {
        return None;
    }
    let seq = u16_at(buf, usa_off)?;
    let sectors = usa_count - 1;
    if sectors <= 8 {
        let mut originals = [(0usize, 0u16); 8];
        for (slot, sector) in originals[..sectors].iter_mut().zip(1..usa_count) {
            let end = sector * RECORD_SECTOR;
            if end > buf.len() || u16_at(buf, end - 2)? != seq {
                return None;
            }
            *slot = (end - 2, u16_at(buf, usa_off + 2 * sector)?);
        }
        for &(pos, original) in &originals[..sectors] {
            buf[pos..pos + 2].copy_from_slice(&original.to_le_bytes());
        }
    } else {
        let mut originals = Vec::with_capacity(sectors);
        for sector in 1..usa_count {
            let end = sector * RECORD_SECTOR;
            if end > buf.len() || u16_at(buf, end - 2)? != seq {
                return None;
            }
            originals.push((end - 2, u16_at(buf, usa_off + 2 * sector)?));
        }
        for (pos, original) in originals {
            buf[pos..pos + 2].copy_from_slice(&original.to_le_bytes());
        }
    }
    Some(())
}

/// (allocated, logical) from a `$DATA` attribute.
fn data_sizes(attr: &[u8], non_resident: bool) -> Option<(u64, u64)> {
    if non_resident {
        let stored = u16_at(attr, 0x0C)? & (0x0001 | 0x8000) != 0 && u16_at(attr, 0x20)? >= 0x48;
        let allocated = if stored && attr.len() >= 0x48 {
            u64_at(attr, 0x40)?
        } else {
            u64_at(attr, 0x28)?
        };
        Some((allocated, u64_at(attr, 0x30)?))
    } else {
        Some((0, resident_value(attr)?.len() as u64))
    }
}

fn resident_value(attr: &[u8]) -> Option<&[u8]> {
    let len = u32_at(attr, 0x10)? as usize;
    let off = u16_at(attr, 0x14)? as usize;
    attr.get(off..off.checked_add(len)?)
}

fn parse_file_name(value: &[u8]) -> Option<FileName> {
    let parent = u64_at(value, 0)? & PARENT_REF_MASK;
    let chars = *value.get(0x40)? as usize;
    let namespace = *value.get(0x41)?;
    let raw = value.get(0x42..0x42 + 2 * chars)?;
    // Fast path: decode UTF-16LE directly into `String` without an intermediate `Vec<u16>`.
    let mut name = String::with_capacity(chars);
    let pairs = raw.as_chunks::<2>().0;
    let mut all_ascii = true;
    for &[lo, hi] in pairs {
        if hi == 0 && lo < 0x80 {
            name.push(lo as char);
        } else {
            all_ascii = false;
            break;
        }
    }
    if !all_ascii {
        name.clear();
        for ch in char::decode_utf16(pairs.iter().map(|c| u16::from_le_bytes(*c))) {
            name.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    }
    Some(FileName { parent, namespace, name })
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REC: usize = 1024;
    const PARENT: u64 = (3 << 48) | 5;
    const FLAG_IN_USE: u16 = 0x01;
    const TYPE_FILE_NAME: u32 = 0x30;
    const TYPE_DATA: u32 = 0x80;
    const TYPE_REPARSE: u32 = 0xC0;
    const NS_DOS: u8 = 2;
    const NS_WIN32: u8 = 1;

    fn put(buf: &mut [u8], off: usize, bytes: &[u8]) {
        buf[off..off + bytes.len()].copy_from_slice(bytes);
    }

    fn align8(n: usize) -> usize {
        (n + 7) & !7
    }

    fn resident_attr(ty: u32, value: &[u8]) -> Vec<u8> {
        let len = align8(0x18 + value.len());
        let mut a = vec![0u8; len];
        put(&mut a, 0, &ty.to_le_bytes());
        put(&mut a, 4, &(len as u32).to_le_bytes());
        put(&mut a, 10, &0x18u16.to_le_bytes());
        put(&mut a, 0x10, &(value.len() as u32).to_le_bytes());
        put(&mut a, 0x14, &0x18u16.to_le_bytes());
        put(&mut a, 0x18, value);
        a
    }

    fn nonresident_attr(ty: u32, attr_flags: u16, allocated: u64, real: u64) -> Vec<u8> {
        let mut a = vec![0u8; 0x50];
        put(&mut a, 0, &ty.to_le_bytes());
        put(&mut a, 4, &0x50u32.to_le_bytes());
        a[8] = 1;
        put(&mut a, 10, &0x40u16.to_le_bytes());
        put(&mut a, 12, &attr_flags.to_le_bytes());
        put(&mut a, 0x20, &0x48u16.to_le_bytes());
        put(&mut a, 0x28, &allocated.to_le_bytes());
        put(&mut a, 0x30, &real.to_le_bytes());
        put(&mut a, 0x38, &real.to_le_bytes());
        a
    }

    fn compressed_attr(attr_flags: u16, unit: u16, allocated: u64, real: u64, compressed: u64) -> Vec<u8> {
        let mut a = nonresident_attr(TYPE_DATA, attr_flags, allocated, real);
        put(&mut a, 0x22, &unit.to_le_bytes());
        put(&mut a, 0x40, &compressed.to_le_bytes());
        a
    }

    fn file_name_value(parent: u64, namespace: u8, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut v = vec![0u8; 0x42 + 2 * units.len()];
        put(&mut v, 0, &parent.to_le_bytes());
        v[0x40] = units.len() as u8;
        v[0x41] = namespace;
        for (i, u) in units.iter().enumerate() {
            put(&mut v, 0x42 + 2 * i, &u.to_le_bytes());
        }
        v
    }

    fn make_record(flags: u16, names: &[(u64, u8, &str)], attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut rec = vec![0u8; REC];
        put(&mut rec, 0, b"FILE");
        put(&mut rec, 4, &0x30u16.to_le_bytes());
        put(&mut rec, 6, &3u16.to_le_bytes());
        put(&mut rec, 0x14, &0x38u16.to_le_bytes());
        put(&mut rec, 0x16, &flags.to_le_bytes());

        let mut all: Vec<Vec<u8>> = names
            .iter()
            .map(|(p, ns, n)| resident_attr(TYPE_FILE_NAME, &file_name_value(*p, *ns, n)))
            .collect();
        all.extend(attrs.iter().cloned());

        let mut off = 0x38;
        for a in &all {
            put(&mut rec, off, a);
            off += a.len();
        }
        put(&mut rec, off, &0xFFFF_FFFFu32.to_le_bytes());

        let seq = 0x0001u16.to_le_bytes();
        put(&mut rec, 0x30, &seq);
        for sector in 1..3 {
            let end = sector * 512;
            let original = [rec[end - 2], rec[end - 1]];
            put(&mut rec, 0x30 + 2 * sector, &original);
            put(&mut rec, end - 2, &seq);
        }
        rec
    }

    #[test]
    fn parses_name_parent_and_sizes() {
        let mut rec = make_record(FLAG_IN_USE, &[(PARENT, NS_WIN32, "hello.txt")], &[]);
        let r = parse_record(&mut rec, 42).expect("record should parse");
        assert_eq!(r.index, 42);
        assert_eq!(r.parent, 5);
        assert_eq!(r.name, "hello.txt");
        assert!(!r.is_dir);
    }

    #[test]
    fn prefers_win32_name_over_dos_name() {
        let mut rec = make_record(
            FLAG_IN_USE,
            &[(5, NS_DOS, "HELLO~1.TXT"), (5, NS_WIN32, "hello world.txt")],
            &[],
        );
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert_eq!(r.name, "hello world.txt");
    }

    #[test]
    fn hard_links_use_first_non_dos_name() {
        let mut rec = make_record(
            FLAG_IN_USE,
            &[(5, NS_WIN32, "first.txt"), (9, NS_WIN32, "second.txt")],
            &[],
        );
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert_eq!(r.parent, 5);
        assert_eq!(r.name, "first.txt");
        assert_eq!(r.extra_links, [(9, "second.txt".to_string())]);
    }

    #[test]
    fn single_link_with_dos_name_has_no_extra_links() {
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_DOS, "HELLO~1.TXT"), (5, NS_WIN32, "hello world.txt")], &[]);
        assert!(parse_record(&mut rec, 1).expect("record should parse").extra_links.is_empty());
    }

    #[test]
    fn non_resident_data_uses_allocated_and_real_size() {
        let data = nonresident_attr(TYPE_DATA, 0, 8192, 5000);
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "data.bin")], &[data]);
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert_eq!(r.allocated, 8192);
        assert_eq!(r.logical, 5000);
        assert!(r.has_unnamed_data);
    }

    #[test]
    fn resident_data_uses_value_length_and_zero_allocation() {
        let data = resident_attr(TYPE_DATA, &[0u8; 300]);
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "small.txt")], &[data]);
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert_eq!(r.allocated, 0);
        assert_eq!(r.logical, 300);
        assert!(r.has_unnamed_data);
    }

    #[test]
    fn sparse_and_compressed_use_compressed_size_on_disk() {
        for (attr_flags, unit) in [(0x8000u16, 0u16), (0x8000, 4), (0x0001, 4)] {
            let data = compressed_attr(attr_flags, unit, 1_048_576, 1_000_000, 65_536);
            let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "sparse.bin")], &[data]);
            let r = parse_record(&mut rec, 1).expect("record should parse");
            assert_eq!(r.allocated, 65_536, "flags {attr_flags:#x}, unit {unit}");
            assert_eq!(r.logical, 1_000_000);
        }
    }

    #[test]
    fn plain_data_ignores_compression_unit() {
        let data = compressed_attr(0, 4, 8192, 5000, 65_536);
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "plain.bin")], &[data]);
        assert_eq!(parse_record(&mut rec, 1).expect("record should parse").allocated, 8192);
    }

    #[test]
    fn flagged_data_too_short_for_compressed_size_uses_allocated() {
        let mut data = nonresident_attr(TYPE_DATA, 0x8000, 8192, 5000);
        data.truncate(0x40);
        put(&mut data, 4, &0x40u32.to_le_bytes());
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "short.bin")], &[data]);
        assert_eq!(parse_record(&mut rec, 1).expect("record should parse").allocated, 8192);
    }

    #[test]
    fn flagged_data_with_short_header_ignores_run_list_bytes() {
        let mut data = nonresident_attr(TYPE_DATA, 0x8000, 8192, 5000);
        data.truncate(0x40);
        data.extend_from_slice(&[0xFF; 16]);
        put(&mut data, 4, &0x50u32.to_le_bytes());
        put(&mut data, 0x20, &0x40u16.to_le_bytes());
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "hdr.bin")], &[data]);
        assert_eq!(parse_record(&mut rec, 1).expect("record should parse").allocated, 8192);
    }

    fn named(mut attr: Vec<u8>) -> Vec<u8> {
        attr[9] = 1;
        attr
    }

    #[test]
    fn named_data_streams_add_size_on_disk_but_not_length() {
        let attrs = [nonresident_attr(TYPE_DATA, 0, 8192, 5000), named(nonresident_attr(TYPE_DATA, 0, 4096, 100))];
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "ads.bin")], &attrs);
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert_eq!((r.allocated, r.logical), (12288, 5000));
    }

    #[test]
    fn overflowing_data_stream_sizes_return_none_instead_of_panicking() {
        let attrs = [
            named(nonresident_attr(TYPE_DATA, 0, u64::MAX, 0)),
            named(nonresident_attr(TYPE_DATA, 0, 1, 0)),
        ];
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "corrupt.bin")], &attrs);
        assert!(parse_any(&mut rec, 1).is_none());

        let attrs = [
            nonresident_attr(TYPE_DATA, 0, u64::MAX, 0),
            named(nonresident_attr(TYPE_DATA, 0, 1, 0)),
        ];
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "corrupt2.bin")], &attrs);
        assert!(parse_any(&mut rec, 1).is_none());
    }

    #[test]
    fn wof_file_counts_its_compressed_stream() {
        let attrs = [compressed_attr(0x8000, 0, 393_216, 393_216, 0), named(nonresident_attr(TYPE_DATA, 0, 16_384, 9_000))];
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "wof.txt")], &attrs);
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert_eq!((r.allocated, r.logical), (16_384, 393_216));
    }

    #[test]
    fn unused_record_returns_none() {
        let mut rec = make_record(0, &[(5, NS_WIN32, "gone.txt")], &[]);
        assert!(parse_record(&mut rec, 1).is_none());
    }

    #[test]
    fn bad_fixup_returns_none() {
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "torn.txt")], &[]);
        rec[510] ^= 0xFF;
        assert!(parse_record(&mut rec, 1).is_none());
    }

    #[test]
    fn extension_record_returns_none() {
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "ext.txt")], &[]);
        rec[0x20] = 5;
        assert!(parse_record(&mut rec, 1).is_none());
    }

    const BASE_REF: u64 = (7 << 48) | 40;

    fn extent_at(vcn: u64, allocated: u64, real: u64) -> Vec<u8> {
        let mut a = nonresident_attr(TYPE_DATA, 0, allocated, real);
        put(&mut a, 0x10, &vcn.to_le_bytes());
        a
    }

    fn extension(names: &[(u64, u8, &str)], attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut rec = make_record(FLAG_IN_USE, names, attrs);
        put(&mut rec, 0x20, &BASE_REF.to_le_bytes());
        rec
    }

    #[test]
    fn extension_record_carries_first_data_extent() {
        let mut rec = extension(&[], &[extent_at(0, 8192, 5000)]);
        let got = parse_any(&mut rec, 99);
        assert_eq!(
            got,
            Some(Parsed::Extension(Extension { base: 40, data: Some((8192, 5000)), ..Default::default() }))
        );
    }

    #[test]
    fn extension_record_carries_file_names_reparse_and_named_streams() {
        let symlink = resident_attr(TYPE_REPARSE, &TAG_SYMLINK.to_le_bytes());
        let ads = named(nonresident_attr(TYPE_DATA, 0, 4096, 100));
        let mut rec = extension(
            &[(5, NS_DOS, "DIR~1"), (PARENT, NS_WIN32, "directory"), (9, NS_WIN32, "link2")],
            &[symlink, ads],
        );
        let got = parse_any(&mut rec, 99);
        assert_eq!(
            got,
            Some(Parsed::Extension(Extension {
                base: 40,
                data: None,
                named_allocated: 4096,
                is_reparse: true,
                names: vec![(5, "directory".into()), (9, "link2".into())],
                dos_name: Some((5, "DIR~1".into())),
            }))
        );
    }

    #[test]
    fn extension_with_only_a_later_extent_is_none() {
        let mut rec = extension(&[], &[extent_at(64, 999, 999)]);
        assert_eq!(parse_any(&mut rec, 99), None);
    }

    #[test]
    fn base_takes_sizes_only_from_the_first_extent() {
        let mut later_only = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "frag.bin")], &[extent_at(64, 999, 999)]);
        let r = parse_record(&mut later_only, 1).expect("record should parse");
        assert_eq!((r.allocated, r.logical), (0, 0));

        let attrs = [extent_at(64, 999, 999), extent_at(0, 8192, 5000)];
        let mut both = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "frag.bin")], &attrs);
        let r = parse_record(&mut both, 1).expect("record should parse");
        assert_eq!((r.allocated, r.logical), (8192, 5000));
    }

    #[test]
    fn nameless_base_is_kept_for_merging_but_not_by_parse_record() {
        let mut rec = make_record(FLAG_IN_USE | 0x02, &[], &[]);
        let Some(Parsed::Base(r)) = parse_any(&mut rec.clone(), 3) else { panic!("expected a base record") };
        assert!(r.name.is_empty() && r.is_dir);
        assert!(parse_record(&mut rec, 3).is_none());
    }

    #[test]
    fn utf16_surrogate_pair_name_decodes() {
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "\u{10348}.bin")], &[]);
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert_eq!(r.name, "\u{10348}.bin");
    }

    #[test]
    fn reparse_flag_is_reported() {
        let symlink = resident_attr(TYPE_REPARSE, &0xA000_000Cu32.to_le_bytes());
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "link")], &[symlink]);
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert!(r.is_reparse);
    }

    #[test]
    fn non_link_reparse_tag_is_not_flagged() {
        let cloud = resident_attr(TYPE_REPARSE, &0x9000_001Au32.to_le_bytes());
        let mut rec = make_record(FLAG_IN_USE, &[(5, NS_WIN32, "placeholder")], &[cloud]);
        let r = parse_record(&mut rec, 1).expect("record should parse");
        assert!(!r.is_reparse);
    }
}
