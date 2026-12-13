//! UEFI variable-store parser: `variable-name → current data`, where
//! Setup reads its live values from. Handles both stores etch341 has
//! seen: AMI's `NVAR` entry runs and the standard EDK2 `$VSS` store
//! (Insyde / Phoenix / EDK2-NVRAM builds). Scans the whole raw image
//! (a store often sits outside the FFS structure `fv.rs` walks), so it
//! runs independently of the walker.
//!
//! Format reference: LongSoft/UEFITool (nvram.cpp). Only what the Setup
//! explorer needs is decoded; GUID stores / extended headers are skipped.

use std::collections::HashMap;

const SIG: &[u8; 4] = b"NVAR";

// --- EDK2 $VSS store ---
const VSS_SIG: &[u8; 4] = b"$VSS";
/// VARIABLE_STORE_FORMATTED — a live, formatted store.
const VSS_FORMATTED: u8 = 0x5A;
/// VARIABLE_STORE_HEALTHY.
const VSS_HEALTHY: u8 = 0xFE;
/// 16-byte $VSS store header: Signature(4) Size(4) Format(1) State(1)
/// Reserved(2) Reserved(4).
const VSS_HDR: usize = 16;
/// Each variable begins with this marker (EFI_VARIABLE_DATA StartId).
const VSS_START_ID: u16 = 0x55AA;
/// Variable state VAR_ADDED — the live copy (others are deleted/partial).
const VSS_VAR_ADDED: u8 = 0x3F;
/// VSS variable header: StartId(2) State(1) Reserved(1) Attributes(4)
/// NameSize(4) DataSize(4) VendorGuid(16).
const VSS_VAR_HDR: usize = 32;

/// NVAR_ENTRY_HEADER: Signature(4) Size(2) Next(3) Attributes(1).
const HDR: usize = 10;

// Entry attribute bits.
const ATTR_RUNTIME: u8 = 0x01;
const ATTR_ASCII_NAME: u8 = 0x02;
const ATTR_GUID: u8 = 0x04;
const ATTR_DATA_ONLY: u8 = 0x08;
const ATTR_EXT_HEADER: u8 = 0x10;
const ATTR_HW_ERROR: u8 = 0x20;
const ATTR_AUTH_WRITE: u8 = 0x40;
const ATTR_VALID: u8 = 0x80;

// Extended-header attribute bits (the byte at the start of the
// trailing extended header).
const EXT_CHECKSUM: u8 = 0x01;
const EXT_AUTH_WRITE: u8 = 0x10;
const EXT_TIME_BASED: u8 = 0x20;

/// An entry's `next` field when it is the last in its chain.
const NO_NEXT: u32 = 0xFF_FFFF;
/// Chain hops followed before giving up (a corrupt store can loop).
const MAX_HOPS: usize = 4096;

/// One copy of a variable's current data, located in the image so an
/// edit can be written back in place.
#[derive(Debug, Clone)]
pub struct VarCopy {
    pub name: String,
    /// Byte range of the variable's data in the image.
    pub data: std::ops::Range<usize>,
    /// Image offset of the NVAR extended-header checksum byte, which
    /// keeps the entry's byte sum at zero and must follow any edit.
    pub checksum: Option<usize>,
    /// Inside another variable: AMI keeps its Setup defaults as an
    /// NVAR store in the data of `StdDefaults` / `MfgDefaults`.
    pub defaults: bool,
    /// Authenticated variable: its data is signed, so it can't be edited.
    pub authenticated: bool,
}

/// Parse every variable store in `image` — AMI NVAR and EDK2 `$VSS` —
/// into `name → data`. The first copy wins (see [`copies`] for the
/// order), so a live store isn't overridden by a backup or defaults.
pub fn parse(image: &[u8]) -> HashMap<String, Vec<u8>> {
    let mut vars = HashMap::new();
    for c in copies(image) {
        vars.entry(c.name).or_insert_with(|| image[c.data].to_vec());
    }
    vars
}

/// Every live copy of every variable: live NVAR stores in image order,
/// then `$VSS`, then AMI defaults stores. For a chained NVAR variable
/// the copy is the chain's last entry, which holds the current value.
pub fn copies(image: &[u8]) -> Vec<VarCopy> {
    let mut out = Vec::new();
    for (start, defaults) in find_stores(image) {
        parse_store(image, start, defaults, &mut out);
    }
    parse_vss(image, &mut out);
    out.sort_by_key(|c| c.defaults); // stable: live copies first
    out
}

/// The copies of `name` an edit should change: every live copy (the
/// primary store and its backup), or, when the variable has none,
/// its defaults copies — firmware with an empty store loads those.
/// Only copies the size of the one [`parse`] shows are kept.
// ponytail: same name + same size stands in for the variable's GUID,
// which NVAR often stores as an index into the volume's GUID table;
// resolve that table if two same-name, same-size variables turn up.
pub fn edit_targets(image: &[u8], name: &str) -> Vec<VarCopy> {
    let all: Vec<VarCopy> = copies(image)
        .into_iter()
        .filter(|c| c.name == name)
        .collect();
    let live = all.iter().any(|c| !c.defaults);
    let chosen: Vec<VarCopy> = all.into_iter().filter(|c| !live || !c.defaults).collect();
    let Some(len) = chosen.first().map(|c| c.data.len()) else {
        return chosen;
    };
    chosen.into_iter().filter(|c| c.data.len() == len).collect()
}

/// Write `value` as `width` little-endian bytes at `offset` in the
/// copy's data, and fix its checksum so the entry still validates.
pub fn write(
    image: &mut [u8],
    c: &VarCopy,
    offset: usize,
    width: u8,
    value: u64,
) -> Result<(), String> {
    if c.authenticated {
        return Err(format!("{} is an authenticated (signed) variable", c.name));
    }
    let w = width as usize;
    if w == 0 || w > 8 || offset + w > c.data.len() {
        return Err(format!(
            "{} has {} bytes; offset {offset} width {w} is outside it",
            c.name,
            c.data.len()
        ));
    }
    let at = c.data.start + offset;
    let new = value.to_le_bytes();
    let mut delta = 0u8;
    for (dst, &b) in image[at..at + w].iter_mut().zip(&new) {
        delta = delta.wrapping_add(b).wrapping_sub(*dst);
        *dst = b;
    }
    if let Some(ck) = c.checksum {
        image[ck] = image[ck].wrapping_sub(delta);
    }
    Ok(())
}

/// Find and parse every healthy `$VSS` store: its variables are a
/// contiguous run of `0x55AA` entries after the 16-byte header, ending
/// at the first non-marker (erased 0xFF free space).
fn parse_vss(image: &[u8], out: &mut Vec<VarCopy>) {
    let mut i = 0;
    while i + VSS_HDR <= image.len() {
        // A real store is formatted + healthy; the signature also occurs
        // by chance inside strings/code, which these two bytes reject.
        if &image[i..i + 4] == VSS_SIG
            && image[i + 8] == VSS_FORMATTED
            && image[i + 9] == VSS_HEALTHY
        {
            let size = u32::from_le_bytes([image[i + 4], image[i + 5], image[i + 6], image[i + 7]])
                as usize;
            // Size is 0xFFFFFFFF for the open active store; otherwise
            // trust it when sane.
            let end = if (VSS_HDR..=image.len() - i).contains(&size) {
                i + size
            } else {
                image.len()
            };
            parse_vss_vars(image, i + VSS_HDR, end, out);
            i = end;
            continue;
        }
        i += 1;
    }
}

fn parse_vss_vars(image: &[u8], mut p: usize, end: usize, out: &mut Vec<VarCopy>) {
    while p + VSS_VAR_HDR <= end {
        if u16::from_le_bytes([image[p], image[p + 1]]) != VSS_START_ID {
            break; // erased free space / end of the used region
        }
        let state = image[p + 2];
        let attrs = u32::from_le_bytes([image[p + 4], image[p + 5], image[p + 6], image[p + 7]]);
        let name_size =
            u32::from_le_bytes([image[p + 8], image[p + 9], image[p + 10], image[p + 11]]) as usize;
        let data_size =
            u32::from_le_bytes([image[p + 12], image[p + 13], image[p + 14], image[p + 15]])
                as usize;
        let name_off = p + VSS_VAR_HDR;
        let data_off = name_off + name_size;
        let entry_end = data_off + data_size;
        if entry_end > end || name_size == 0 || name_size > 1024 {
            break; // malformed — stop rather than desync
        }
        // Live copy only (deleted / in-transition copies are skipped).
        if state == VSS_VAR_ADDED {
            let name = ucs2z(&image[name_off..data_off]);
            if !name.is_empty() {
                out.push(VarCopy {
                    name,
                    data: data_off..entry_end,
                    checksum: None,
                    defaults: false,
                    // EFI_VARIABLE_(TIME_BASED_)AUTHENTICATED_WRITE_ACCESS
                    authenticated: attrs & 0x30 != 0,
                });
            }
        }
        p = (entry_end + 3) & !3; // 4-byte aligned
    }
}

/// Decode a NUL-terminated little-endian UCS-2 name.
fn ucs2z(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// The signature `NVAR` also appears by chance inside strings and
/// compressed data. A real store is a long contiguous run of entries;
/// coincidental hits form runs of one or two. Require a minimum run
/// length to tell them apart.
const MIN_RUN: usize = 8;

/// Find store starts: offsets that begin a contiguous run of at least
/// `MIN_RUN` NVAR entries. Skips past each accepted run so a stray
/// `NVAR` byte *inside* a real store can't spawn a misaligned second
/// store. Returns `(start, defaults)`: a store that starts inside a
/// shorter run — the `StdDefaults` / `MfgDefaults` variable wrapping
/// it — is a defaults store.
fn find_stores(image: &[u8]) -> Vec<(usize, bool)> {
    let mut starts = Vec::new();
    let mut wrappers: Vec<std::ops::Range<usize>> = Vec::new();
    let mut i = 0;
    while i + HDR <= image.len() {
        if &image[i..i + 4] == SIG {
            let (count, end) = walk_extent(image, i);
            if count >= MIN_RUN {
                starts.push((i, wrappers.iter().any(|w| w.contains(&i))));
                i = end;
                continue;
            }
            if count > 0 {
                wrappers.push(i..end);
            }
        }
        i += 1;
    }
    starts
}

/// Follow contiguous NVAR entries from `start`; return (entry count,
/// offset just past the last entry).
fn walk_extent(image: &[u8], start: usize) -> (usize, usize) {
    let mut off = start;
    let mut count = 0;
    while let Some(size) = entry_size(image, off) {
        off += size;
        count += 1;
    }
    (count, off)
}

/// Size of the NVAR entry at `off`, when one is there and fits.
fn entry_size(image: &[u8], off: usize) -> Option<usize> {
    if off + HDR > image.len() || &image[off..off + 4] != SIG {
        return None;
    }
    let size = u16::from_le_bytes([image[off + 4], image[off + 5]]) as usize;
    (size >= HDR && off + size <= image.len()).then_some(size)
}

fn parse_store(image: &[u8], start: usize, defaults: bool, out: &mut Vec<VarCopy>) {
    let mut off = start;
    while let Some(size) = entry_size(image, off) {
        let attrs = image[off + 9];
        if attrs & ATTR_VALID != 0
            && attrs & ATTR_DATA_ONLY == 0
            && let Some((name, data_start)) = parse_name(&image[off..off + size], attrs)
        {
            // Updates append data-only entries and link them through
            // `next`; the chain's last entry holds the current value.
            let (mut tail, mut tail_size, mut tail_data) = (off, size, off + data_start);
            let mut authenticated = attrs & ATTR_AUTH_WRITE != 0;
            for _ in 0..MAX_HOPS {
                let next =
                    u32::from_le_bytes([image[tail + 6], image[tail + 7], image[tail + 8], 0]);
                if next == NO_NEXT || next == 0 {
                    break;
                }
                let n = tail + next as usize;
                let Some(n_size) = entry_size(image, n) else {
                    break; // broken link: keep the last good entry
                };
                tail = n;
                tail_size = n_size;
                tail_data = n + HDR;
                authenticated |= image[n + 9] & ATTR_AUTH_WRITE != 0;
            }
            if let Some(mut copy) = entry_data(image, tail, tail_size, tail_data) {
                copy.name = name;
                copy.defaults = defaults;
                copy.authenticated |= authenticated;
                out.push(copy);
            }
        }
        off += size;
    }
}

/// The data range of the entry at `off`, minus its trailing extended
/// header when it has one.
fn entry_data(image: &[u8], off: usize, size: usize, data_start: usize) -> Option<VarCopy> {
    let mut end = off + size;
    let mut checksum = None;
    let mut authenticated = false;
    if image[off + 9] & ATTR_EXT_HEADER != 0 {
        // Layout: ExtAttributes … [Checksum] Size(u16) at the very end.
        let ext = u16::from_le_bytes([image[end - 2], image[end - 1]]) as usize;
        if ext < 3 || data_start + ext > end {
            return None;
        }
        let ext_attrs = image[end - ext];
        if ext_attrs & EXT_CHECKSUM != 0 {
            checksum = Some(end - 3);
        }
        authenticated = ext_attrs & (EXT_AUTH_WRITE | EXT_TIME_BASED) != 0;
        end -= ext;
    }
    (data_start <= end).then(|| VarCopy {
        name: String::new(),
        data: data_start..end,
        checksum,
        defaults: false,
        authenticated,
    })
}

/// A head entry's name and the offset of its data within `entry`.
/// Entry layout after the 10-byte header: [GUID(16) or guid-index(1)],
/// then Name (ASCII or UCS-2, NUL-terminated), then data.
fn parse_name(entry: &[u8], attrs: u8) -> Option<(String, usize)> {
    let mut p = HDR;
    p += if attrs & ATTR_GUID != 0 { 16 } else { 1 };

    let (name, name_len) = if attrs & ATTR_ASCII_NAME != 0 {
        let end = entry.get(p..)?.iter().position(|&c| c == 0)?;
        (
            String::from_utf8_lossy(&entry[p..p + end]).into_owned(),
            end + 1,
        )
    } else {
        let bytes = entry.get(p..)?;
        let mut units = Vec::new();
        let mut i = 0;
        while i + 2 <= bytes.len() {
            let u = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
            i += 2;
            if u == 0 {
                break;
            }
            units.push(u);
        }
        (String::from_utf16_lossy(&units), i)
    };
    p += name_len;

    if name.is_empty() || p > entry.len() {
        return None;
    }
    Some((name, p))
}

/// Read a little-endian value of `width` bytes at `offset` in a
/// variable's data — the Setup-value lookup used by the join.
pub fn read_at(data: &[u8], offset: usize, width: u8) -> Option<u64> {
    let w = width as usize;
    let s = data.get(offset..offset + w)?;
    let mut v = [0u8; 8];
    v[..w].copy_from_slice(s);
    Some(u64::from_le_bytes(v))
}

const _: u8 = ATTR_RUNTIME | ATTR_HW_ERROR;

#[cfg(test)]
mod tests {
    use super::*;

    /// Build one NVAR entry with an ASCII name + inline GUID.
    fn entry(name: &str, data: &[u8], valid: bool, data_only: bool) -> Vec<u8> {
        let mut attrs = ATTR_ASCII_NAME | ATTR_GUID;
        if valid {
            attrs |= ATTR_VALID;
        }
        if data_only {
            attrs |= ATTR_DATA_ONLY;
        }
        let mut e = Vec::new();
        e.extend_from_slice(SIG);
        e.extend_from_slice(&[0, 0]); // size, patched below
        e.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // next (none)
        e.push(attrs);
        e.extend_from_slice(&[0xAA; 16]); // guid
        e.extend_from_slice(name.as_bytes());
        e.push(0);
        e.extend_from_slice(data);
        let size = e.len() as u16;
        e[4..6].copy_from_slice(&size.to_le_bytes());
        e
    }

    /// Concatenate entries into a store, padding with filler entries to
    /// clear the `MIN_RUN` run-length threshold that rejects stray
    /// coincidental `NVAR` bytes.
    fn store(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut s = Vec::new();
        for e in entries {
            s.extend_from_slice(e);
        }
        for k in 0..MIN_RUN.saturating_sub(entries.len()) {
            s.extend_from_slice(&entry(&format!("_pad{k}"), &[0], true, false));
        }
        s
    }

    #[test]
    fn parses_named_entries_and_reads_values() {
        let mut img = vec![0xFF; 64]; // padding before the store
        img.extend_from_slice(&store(&[
            entry("Setup", &[0x11, 0x22, 0x33, 0x44], true, false),
            entry("Other", &[0x01], true, false),
        ]));
        img.extend(vec![0xFF; 32]);

        let vars = parse(&img);
        assert_eq!(vars["Setup"], vec![0x11, 0x22, 0x33, 0x44]);
        assert_eq!(read_at(&vars["Setup"], 0, 1), Some(0x11));
        assert_eq!(read_at(&vars["Setup"], 2, 2), Some(0x4433));
        assert!(vars.contains_key("Other"));
    }

    #[test]
    fn skips_invalid_and_data_only_entries() {
        let img = store(&[
            entry("Ghost", &[0x00], false, false), // invalid
            entry("Chain", &[0x00], true, true),   // data-only
            entry("Real", &[0x99], true, false),
        ]);
        let vars = parse(&img);
        assert!(!vars.contains_key("Ghost"));
        assert!(!vars.contains_key("Chain"));
        assert_eq!(vars["Real"], vec![0x99]);
    }

    #[test]
    fn first_entry_wins_over_backup() {
        // The primary store is walked first; its live copy must not be
        // clobbered by a later (backup) entry of the same name.
        let img = store(&[
            entry("Setup", &[0x01], true, false),
            entry("Setup", &[0x02], true, false),
        ]);
        let vars = parse(&img);
        assert_eq!(vars["Setup"], vec![0x01]);
    }

    /// A data-only chain link carrying a newer value.
    fn link(data: &[u8]) -> Vec<u8> {
        let mut e = SIG.to_vec();
        e.extend_from_slice(&((HDR + data.len()) as u16).to_le_bytes());
        e.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
        e.push(ATTR_VALID | ATTR_DATA_ONLY);
        e.extend_from_slice(data);
        e
    }

    fn set_next(e: &mut [u8], next: usize) {
        e[6..9].copy_from_slice(&(next as u32).to_le_bytes()[..3]);
    }

    /// The NVAR checksum invariant: data + extended header, the size
    /// field and the attributes sum to zero.
    fn nvar_sum(e: &[u8]) -> u8 {
        e[4..6]
            .iter()
            .chain(&e[9..10])
            .chain(&e[HDR..])
            .fold(0u8, |a, &b| a.wrapping_add(b))
    }

    #[test]
    fn chained_variable_reads_and_edits_its_last_link() {
        let mut head = entry("Setup", &[0x01, 0x02], true, false);
        let mut mid = link(&[0x03, 0x04]);
        let tail = link(&[0x05, 0x06]);
        let (h, m) = (head.len(), mid.len());
        set_next(&mut head, h);
        set_next(&mut mid, m);
        let mut img = store(&[head, mid, tail]);
        assert_eq!(parse(&img)["Setup"], vec![0x05, 0x06]);

        let t = edit_targets(&img, "Setup");
        assert_eq!(t.len(), 1);
        write(&mut img, &t[0], 1, 1, 0x99).unwrap();
        assert_eq!(parse(&img)["Setup"], vec![0x05, 0x99]);
    }

    #[test]
    fn extended_header_is_not_data_and_its_checksum_follows_edits() {
        let mut e = SIG.to_vec();
        e.extend_from_slice(&[0, 0, 0xFF, 0xFF, 0xFF]);
        e.push(ATTR_VALID | ATTR_ASCII_NAME | ATTR_GUID | ATTR_EXT_HEADER);
        e.extend_from_slice(&[0xAA; 16]);
        e.extend_from_slice(b"Setup\0");
        e.extend_from_slice(&[0x10, 0x20]); // data
        e.extend_from_slice(&[EXT_CHECKSUM, 0, 4, 0]); // ext attrs, checksum, size
        let len = e.len() as u16;
        e[4..6].copy_from_slice(&len.to_le_bytes());
        let ck = e.len() - 3;
        e[ck] = 0u8.wrapping_sub(nvar_sum(&e));
        assert_eq!(nvar_sum(&e), 0);

        let mut img = store(&[e]);
        assert_eq!(parse(&img)["Setup"], vec![0x10, 0x20]);
        let t = edit_targets(&img, "Setup");
        assert!(t[0].checksum.is_some());
        write(&mut img, &t[0], 0, 2, 0xBEEF).unwrap();
        assert_eq!(parse(&img)["Setup"], vec![0xEF, 0xBE]);
        let size = u16::from_le_bytes([img[4], img[5]]) as usize;
        assert_eq!(nvar_sum(&img[..size]), 0);
    }

    #[test]
    fn defaults_store_loses_to_live_and_is_edited_only_without_one() {
        // AMI wraps its defaults store in a `StdDefaults` variable.
        let defaults = entry(
            "StdDefaults",
            &store(&[entry("Setup", &[0x07], true, false)]),
            true,
            false,
        );
        let mut img = defaults.clone();
        img.extend_from_slice(&store(&[entry("Setup", &[0x08], true, false)]));

        assert_eq!(parse(&img)["Setup"], vec![0x08]);
        let t = edit_targets(&img, "Setup");
        assert_eq!(t.len(), 1);
        assert!(!t[0].defaults);

        // Defaults only (a never-booted image): edit those.
        let t = edit_targets(&defaults, "Setup");
        assert_eq!(t.len(), 1);
        assert!(t[0].defaults);
    }

    #[test]
    fn write_refuses_out_of_range_and_signed_variables() {
        let mut img = store(&[entry("Setup", &[0x01, 0x02], true, false)]);
        let mut c = edit_targets(&img, "Setup").remove(0);
        assert!(write(&mut img, &c, 1, 2, 0).is_err());
        c.authenticated = true;
        assert!(write(&mut img, &c, 0, 1, 0).is_err());
    }

    // --- $VSS ---

    fn ucs2(s: &str) -> Vec<u8> {
        let mut v: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        v.extend_from_slice(&[0, 0]); // NUL terminator
        v
    }

    fn vss_var(name: &str, state: u8, data: &[u8]) -> Vec<u8> {
        let nm = ucs2(name);
        let mut v = VSS_START_ID.to_le_bytes().to_vec();
        v.push(state);
        v.push(0); // reserved
        v.extend_from_slice(&7u32.to_le_bytes()); // attributes
        v.extend_from_slice(&(nm.len() as u32).to_le_bytes());
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(&[0xAB; 16]); // vendor guid
        v.extend_from_slice(&nm);
        v.extend_from_slice(data);
        while !v.len().is_multiple_of(4) {
            v.push(0xFF);
        }
        v
    }

    #[test]
    fn parses_vss_store() {
        let mut store = VSS_SIG.to_vec();
        store.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // size: open store
        store.push(VSS_FORMATTED);
        store.push(VSS_HEALTHY);
        store.extend_from_slice(&[0u8; 6]); // reserved
        store.extend_from_slice(&vss_var("Setup", VSS_VAR_ADDED, &[0x11, 0x22, 0x33]));
        store.extend_from_slice(&vss_var("Ghost", 0x7F, &[0x00])); // deleted → skipped
        store.extend_from_slice(&vss_var("Other", VSS_VAR_ADDED, &[0x99]));
        store.extend_from_slice(&[0xFF; 32]); // erased free space

        // Place the store mid-image so the scanner has to find it.
        let mut img = vec![0u8; 64];
        img.extend_from_slice(&store);

        let vars = parse(&img);
        assert_eq!(vars["Setup"], vec![0x11, 0x22, 0x33]);
        assert_eq!(vars["Other"], vec![0x99]);
        assert!(!vars.contains_key("Ghost")); // deleted state
        assert_eq!(read_at(&vars["Setup"], 1, 2), Some(0x3322));
    }

    #[test]
    fn vss_rejects_unformatted_signature() {
        // "$VSS" that isn't formatted+healthy (e.g. a string) is ignored.
        let mut img = VSS_SIG.to_vec();
        img.extend_from_slice(&[0xAA; 12]); // wrong format/state bytes
        assert!(parse(&img).is_empty());
    }
}
