//! Portable forms of log records and snapshots, for the sync client (see `SYNC.md`).
//!
//! A `catalog.log` record or a `catalog.snap` holds **absolute** paths (`Source::File`), which mean
//! nothing on another device whose library lives elsewhere. The portable form replaces the matched
//! **root** prefix in those paths with `@NAME`, so a record made on one device can be applied on any
//! other: the receiver puts its own root back and re-encodes the record with a matching CRC
//! ([`encode_record`] recomputes it, exactly as the journal does).
//!
//! Roots ([`Roots`]): `@LIB` is the library folder (implicit); further named roots come from the
//! device's `<library>/.sync/roots.json` (`USERDATA`, `SDCARD`…), because a library's photos can
//! live outside it. The **longest** matching root wins, so a named root holding the library folder
//! never shadows `@LIB`. A device that does not know a root keeps `@NAME/…` as it is: the photo
//! shows as offline there, and its ratings and edits still apply. Paths under no root stay absolute
//! and are reported (`outside_library`).
//!
//! Records carry **per-device** ops too (`SetBrowsed`, `SetLocal`: Local browsing state). Those are
//! replaced by an empty [`Op::Batch`] in the portable form: the record keeps its `seq` (and so the
//! log stays gap-free and every device's stream identical), but no device applies another's
//! browsing state. The writer keeps its real record in its own log; only the stream is neutral.

use serde::Deserialize;

use crate::journal::{VERSION, decode_record, encode_record};
use crate::{Catalog, CatalogError, Op, Result, Source};

/// Placeholder for the library root in a portable path; the same as `lightcraft_sync_proto::LIB_ROOT`.
pub const LIB_ROOT: &str = "@LIB";
const FORMAT: &str = "lightcraft-catalog";

/// The roots this device resolves portable paths against: `LIB` (the library folder) plus the named
/// roots of `<library>/.sync/roots.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Roots {
    lib: String,
    /// (name, local absolute path); `LIB` is never in here.
    named: Vec<(String, String)>,
}

impl Roots {
    pub fn new(lib: impl Into<String>) -> Roots {
        Roots { lib: lib.into(), named: Vec::new() }
    }

    /// Add (or replace) a named root. `LIB` is the library folder and cannot be set here.
    pub fn with(mut self, name: &str, path: &str) -> Roots {
        let name = name.trim().trim_start_matches('@');
        if name.is_empty() || name.eq_ignore_ascii_case("LIB") || path.trim().is_empty() {
            return self;
        }
        let path = path.trim().trim_end_matches(['/', '\\']).to_string();
        self.named.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.named.push((name.to_string(), path));
        self
    }

    pub fn lib(&self) -> &str {
        &self.lib
    }

    pub fn named(&self) -> &[(String, String)] {
        &self.named
    }

    /// The local path a portable path names, when this device knows its root.
    pub fn local_path(&self, portable: &str) -> Option<String> {
        let (label, rest) = split_label(portable)?;
        let root = if label.eq_ignore_ascii_case(LIB_ROOT) {
            self.lib.trim_end_matches(['/', '\\'])
        } else {
            let name = &label[1..];
            match self.named.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                Some((_, path)) if !path.is_empty() => path.as_str(),
                _ => return None,
            }
        };
        if root.is_empty() {
            return None;
        }
        Some(format!("{root}{rest}"))
    }

    /// The portable path for a local path: the longest root that holds it.
    pub fn portable_path(&self, path: &str) -> Option<String> {
        let mut best: Option<(usize, String)> = None;
        for (label, root) in self.entries() {
            let Some(rest) = strip_root(path, root) else { continue };
            // A portable path crosses to devices that only split on '/': Windows' '\' would stay
            // inside one name there.
            let rest = rest.replace('\\', "/");
            if best.as_ref().is_none_or(|(len, _)| root.len() > *len) {
                best = Some((root.len(), format!("{label}{rest}")));
            }
        }
        best.map(|(_, p)| p)
    }

    /// The roots as ("@NAME", path), longest path first so the most specific one wins (`@LIB`
    /// before a named root that holds the library folder).
    fn entries(&self) -> Vec<(String, &str)> {
        let mut v: Vec<(String, &str)> = Vec::with_capacity(self.named.len() + 1);
        v.push((LIB_ROOT.to_string(), self.lib.trim_end_matches(['/', '\\'])));
        for (name, path) in &self.named {
            if !path.trim_matches(['/', '\\']).is_empty() {
                v.push((format!("@{name}"), path.as_str()));
            }
        }
        v.sort_by_key(|(_, path)| std::cmp::Reverse(path.len()));
        v
    }
}

/// `(@NAME, rest)` of a portable path, `rest` starting with its separator; `None` without a label.
fn split_label(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix('@')?;
    let end = rest.find(['/', '\\']).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let at = 1 + end;
    Some((&path[..at], &path[at..]))
}

/// One ready-to-send record: `line` is the portable JSON line, without the trailing newline.
#[derive(Clone, Debug, PartialEq)]
pub struct PortableRecord {
    pub seq: u64,
    pub line: String,
    /// The record held only per-device ops: they were replaced by an empty batch.
    pub device_local: bool,
    /// A path was outside the library root and was left as it is (it will not resolve elsewhere).
    pub outside_library: bool,
}

/// A portable snapshot: `json` is the whole `catalog.snap` content (with the newline).
#[derive(Clone, Debug, PartialEq)]
pub struct PortableSnapshot {
    pub seq: u64,
    pub json: String,
}

/// Rewrite `line` for sending: rooted paths become `@NAME/…`, per-device ops are dropped.
pub fn to_portable(line: &str, library_root: &str) -> Result<PortableRecord> {
    to_portable_with(line, &Roots::new(library_root))
}

/// [`to_portable`] against this device's whole root table.
pub fn to_portable_with(line: &str, roots: &Roots) -> Result<PortableRecord> {
    let (seq, op) = decode_record(line).ok_or_else(|| CatalogError::Corrupt("sync: malformed or unknown log record (CRC or op)".into()))?;
    let mut dropped = false;
    let op = sent_op(op, &mut dropped);
    let mut outside = false;
    let mut op = op;
    rewrite_op(&mut op, roots, true, &mut outside);
    Ok(PortableRecord { seq, line: encode_record(seq, &op), device_local: dropped, outside_library: outside })
}

/// Rewrite a portable record for this device: `@NAME/…` becomes the local path, when its root is
/// known here (an unknown root is kept as it is: the photo is offline on this device).
pub fn from_portable(line: &str, library_root: &str) -> Result<String> {
    from_portable_with(line, &Roots::new(library_root))
}

/// [`from_portable`] against this device's whole root table.
pub fn from_portable_with(line: &str, roots: &Roots) -> Result<String> {
    let (seq, mut op) = decode_record(line).ok_or_else(|| CatalogError::Corrupt("sync: malformed or unknown portable record (CRC or op)".into()))?;
    let mut outside = false;
    rewrite_op(&mut op, roots, false, &mut outside);
    Ok(encode_record(seq, &op))
}

/// The portable form of a whole `catalog.snap` (for seeding a device).
pub fn snapshot_to_portable(snap: &str, library_root: &str) -> Result<PortableSnapshot> {
    snapshot_to_portable_with(snap, &Roots::new(library_root))
}

/// [`snapshot_to_portable`] against this device's whole root table.
pub fn snapshot_to_portable_with(snap: &str, roots: &Roots) -> Result<PortableSnapshot> {
    let (seq, mut catalog) = parse_snapshot(snap)?;
    let mut outside = false;
    catalog.rewrite_sources(&mut |source| rewrite_source(source, roots, true, &mut outside));
    if outside {
        log::warn!("sync: some snapshot paths are under no root and will not resolve on other devices");
    }
    Ok(PortableSnapshot { seq, json: snapshot_json(seq, &catalog) })
}

/// A portable snapshot rewritten for this device: `(seq, snap bytes, catalog)`.
///
/// The catalog still holds the snapshot's shared segmentation grids: call [`Catalog::repair`]
/// before making it the live catalog (as `Journal::open` does). The bytes must be written verbatim.
pub fn snapshot_from_portable(snap: &str, library_root: &str) -> Result<(u64, String, Catalog)> {
    snapshot_from_portable_with(snap, &Roots::new(library_root))
}

/// [`snapshot_from_portable`] against this device's whole root table.
pub fn snapshot_from_portable_with(snap: &str, roots: &Roots) -> Result<(u64, String, Catalog)> {
    let (seq, mut catalog) = parse_snapshot(snap)?;
    let mut outside = false;
    catalog.rewrite_sources(&mut |source| rewrite_source(source, roots, false, &mut outside));
    Ok((seq, snapshot_json(seq, &catalog), catalog))
}

#[derive(Deserialize)]
struct Envelope {
    format: String,
    version: u32,
    seq: u64,
    catalog: Catalog,
}

fn parse_snapshot(snap: &str) -> Result<(u64, Catalog)> {
    let e: Envelope = serde_json::from_str(snap).map_err(|e| CatalogError::Corrupt(format!("sync snapshot: {e}")))?;
    if e.format != FORMAT {
        return Err(CatalogError::Corrupt(format!("sync snapshot: not a LightCraft catalog (format {:?})", e.format)));
    }
    if e.version > VERSION {
        return Err(CatalogError::Newer(format!("sync snapshot is catalog format v{}; this version reads v{VERSION} and older", e.version)));
    }
    Ok((e.seq, e.catalog))
}

fn snapshot_json(seq: u64, catalog: &Catalog) -> String {
    let body = serde_json::to_string(catalog).unwrap_or_default();
    format!("{{\"format\":\"{FORMAT}\",\"version\":{VERSION},\"seq\":{seq},\"catalog\":{body}}}\n")
}

/// The ops a record sends: per-device ops are dropped (recursively through batches).
fn sent_op(op: Op, dropped: &mut bool) -> Op {
    match op {
        Op::SetBrowsed { .. } | Op::SetLocal { .. } => {
            *dropped = true;
            Op::Batch { ops: Vec::new() }
        }
        Op::Batch { ops } => {
            let mut kept = Vec::with_capacity(ops.len());
            for op in ops {
                let op = sent_op(op, dropped);
                if !matches!(&op, Op::Batch { ops } if ops.is_empty()) {
                    kept.push(op);
                }
            }
            Op::Batch { ops: kept }
        }
        op => op,
    }
}

fn rewrite_op(op: &mut Op, roots: &Roots, to_portable: bool, outside: &mut bool) {
    match op {
        Op::AddPhoto { photo } => rewrite_source(&mut photo.source, roots, to_portable, outside),
        Op::SetFile { source, .. } | Op::Relink { source, .. } => rewrite_source(source, roots, to_portable, outside),
        Op::SetFolderRecord { folder, .. } => {
            if let Some(path) = rewrite_path(folder, roots, to_portable) {
                *folder = path;
            } else {
                *outside = true;
            }
        }
        Op::Batch { ops } => {
            for op in ops {
                rewrite_op(op, roots, to_portable, outside);
            }
        }
        _ => {}
    }
}

fn rewrite_source(source: &mut Source, roots: &Roots, to_portable: bool, outside: &mut bool) {
    let Source::File { path } = source else { return };
    if let Some(ported) = rewrite_path(path, roots, to_portable) {
        *path = ported;
    } else {
        *outside = true;
    }
}

/// The path through this device's roots, or `None` when it is under none (left as-is).
fn rewrite_path(path: &str, roots: &Roots, to_portable: bool) -> Option<String> {
    if to_portable {
        roots.portable_path(path)
    } else {
        // a portable path: resolved when this device knows its root, else kept as it is
        roots.local_path(path)
    }
}

/// The rest of `path` after `root` (starting with its separator), when `path` is `root` or inside it.
fn strip_root<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let root = root.trim_end_matches(['/', '\\']);
    if root.is_empty() || !path.is_char_boundary(root.len()) {
        return None;
    }
    let (head, rest) = path.split_at(root.len());
    let same = head == root || (cfg!(windows) && head.eq_ignore_ascii_case(root));
    if same && (rest.is_empty() || rest.starts_with(['/', '\\'])) { Some(rest) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Photo;

    fn photo(path: &str) -> Op {
        Op::AddPhoto { photo: Box::new(Photo::new(crate::PhotoId(7), Source::File { path: path.into() }, "a.jpg", "JPEG", 10, 10, "t")) }
    }

    fn path_of(op: &Op) -> String {
        match op {
            Op::AddPhoto { photo } => match &photo.source {
                Source::File { path } => path.clone(),
                Source::Demo { .. } => panic!("demo"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rooted_paths_round_trip_through_another_root() {
        let op = photo("/pictures/LightCraft Library/Originals/2026/a.jpg");
        let line = encode_record(3, &op);
        let p = to_portable(&line, "/pictures/LightCraft Library").unwrap();
        assert_eq!(p.seq, 3);
        assert!(!p.device_local && !p.outside_library);
        assert!(p.line.contains("@LIB/Originals/2026/a.jpg"), "{}", p.line);
        let local = from_portable(&p.line, "D:\\Photos\\LC").unwrap();
        let (seq, back) = decode_record(&local).unwrap();
        assert_eq!(seq, 3);
        assert_eq!(path_of(&back), "D:\\Photos\\LC/Originals/2026/a.jpg");
        // and it is a stable portable form: back to the sender's view again
        let again = to_portable(&local, "D:\\Photos\\LC").unwrap();
        assert_eq!(again.line, p.line);
    }

    #[test]
    fn paths_outside_the_root_are_kept_and_flagged() {
        let line = encode_record(1, &photo("/volumes/card/DCIM/a.jpg"));
        let p = to_portable(&line, "/home/me/LightCraft Library").unwrap();
        assert!(p.outside_library && !p.device_local);
        assert_eq!(p.line, line, "unchanged apart from the re-encode");
        let local = from_portable(&p.line, "/other/root").unwrap();
        assert_eq!(path_of(&decode_record(&local).unwrap().1), "/volumes/card/DCIM/a.jpg");
    }

    #[test]
    fn per_device_ops_are_neutralised_but_keep_their_seq() {
        let op =
            Op::Batch { ops: vec![Op::SetBrowsed { folder: "/x".into(), at: Some("t".into()) }, Op::SetRating { id: crate::PhotoId(1), rating: 4 }] };
        let p = to_portable(&encode_record(9, &op), "/lib").unwrap();
        assert!(p.device_local);
        assert_eq!(p.seq, 9);
        let (seq, sent) = decode_record(&p.line).unwrap();
        assert_eq!(seq, 9);
        match sent {
            Op::Batch { ops } => assert_eq!(ops, vec![Op::SetRating { id: crate::PhotoId(1), rating: 4 }]),
            other => panic!("{other:?}"),
        }
        // a record of only device-local ops is an empty batch, never a gap
        let p = to_portable(&encode_record(10, &Op::SetLocal { id: crate::PhotoId(1), local: true }), "/lib").unwrap();
        assert!(p.device_local);
        assert_eq!(decode_record(&p.line).unwrap().1, Op::Batch { ops: Vec::new() });
    }

    #[test]
    fn a_snapshot_ports_its_photos_and_keeps_its_seq() {
        let mut c = Catalog::new();
        let id = c.alloc_photo_id();
        c.apply(photo("/lib/Originals/a.jpg").clone()).unwrap();
        let _ = id;
        let snap = snapshot_json(4, &c);
        let p = snapshot_to_portable(&snap, "/lib").unwrap();
        assert_eq!(p.seq, 4);
        let (seq, bytes, back) = snapshot_from_portable(&p.json, "/mnt/lib").unwrap();
        assert_eq!(seq, 4);
        assert!(bytes.contains("\"seq\":4"));
        let op = &mut back.photos().next().map(|p| p.source.clone()).unwrap();
        match op {
            Source::File { path } => assert_eq!(path, "/mnt/lib/Originals/a.jpg"),
            Source::Demo { .. } => panic!("demo"),
        }
    }

    #[test]
    fn a_portable_snapshot_of_a_demo_library_parses() {
        let snap = snapshot_json(1, &Catalog::new());
        let p = snapshot_to_portable(&snap, "/lib").unwrap();
        let (seq, _, c) = snapshot_from_portable(&p.json, "/lib").unwrap();
        assert_eq!(seq, 1);
        assert!(c.is_empty());
    }

    #[test]
    fn strip_root_needs_a_separator() {
        assert_eq!(strip_root("/lib/a", "/lib"), Some("/a"));
        assert_eq!(strip_root("/library/a", "/lib"), None);
        assert_eq!(strip_root("/lib", "/lib/"), Some(""));
        assert_eq!(strip_root("/a", ""), None);
    }

    #[test]
    fn a_windows_path_becomes_a_portable_path_with_forward_slashes() {
        let roots = Roots::new("C:\\Library").with("SDCARD", "D:\\card");
        assert_eq!(roots.portable_path("C:\\Library\\Originals\\a.jpg").as_deref(), Some("@LIB/Originals/a.jpg"));
        assert_eq!(roots.portable_path("D:\\card\\DCIM\\b.jpg").as_deref(), Some("@SDCARD/DCIM/b.jpg"));
    }

    #[test]
    fn named_roots_pick_the_longest_and_round_trip() {
        let roots = Roots::new("/home/me/userdata/Pictures/LightCraft Library").with("USERDATA", "/home/me/userdata").with("SDCARD", "/media/card");
        // the library sits under USERDATA: the longer, more specific root wins
        let line = encode_record(1, &photo("/home/me/userdata/Pictures/LightCraft Library/Originals/a.jpg"));
        let p = to_portable_with(&line, &roots).unwrap();
        assert!(p.line.contains("@LIB/Originals/a.jpg"), "{}", p.line);
        assert!(!p.outside_library);
        let line = encode_record(2, &photo("/home/me/userdata/elsewhere/b.jpg"));
        let p = to_portable_with(&line, &roots).unwrap();
        assert!(p.line.contains("@USERDATA/elsewhere/b.jpg"), "{}", p.line);
        let line = encode_record(3, &photo("/media/card/DCIM/c.jpg"));
        let p = to_portable_with(&line, &roots).unwrap();
        assert!(p.line.contains("@SDCARD/DCIM/c.jpg"), "{}", p.line);
        // another device puts its own roots back
        let other = Roots::new("D:\\LC").with("USERDATA", "E:\\userdata").with("SDCARD", "F:\\card");
        let local = from_portable_with(&p.line, &other).unwrap();
        assert_eq!(path_of(&decode_record(&local).unwrap().1), "F:\\card/DCIM/c.jpg");
        // and back to a portable form is stable
        assert_eq!(to_portable_with(&local, &other).unwrap().line, p.line);
    }

    #[test]
    fn an_unknown_root_is_kept_as_it_is_not_rewritten() {
        let portable = encode_record(4, &photo("@SDCARD/DCIM/c.jpg"));
        let roots = Roots::new("/home/me/LightCraft Library");
        let local = from_portable_with(&portable, &roots).unwrap();
        let (_, op) = decode_record(&local).unwrap();
        assert_eq!(path_of(&op), "@SDCARD/DCIM/c.jpg");
        let empty = snapshot_json(4, &Catalog::new());
        let (_, bytes, catalog) = snapshot_from_portable_with(&empty, &roots).unwrap();
        assert!(bytes.contains("\"seq\":4"));
        assert!(catalog.is_empty());
        // a snapshot naming an unknown root keeps it too
        let mut c = Catalog::new();
        c.apply(photo("/media/card/DCIM/c.jpg").clone()).unwrap();
        let snap = snapshot_json(5, &c);
        let p = snapshot_to_portable_with(&snap, &Roots::new("/lib").with("SDCARD", "/media/card")).unwrap();
        assert!(p.json.contains("@SDCARD/DCIM/c.jpg"), "{}", p.json);
        let (_, _, back) = snapshot_from_portable_with(&p.json, &roots).unwrap();
        let source = back.photos().next().map(|p| p.source.clone()).unwrap();
        match source {
            Source::File { path } => assert_eq!(path, "@SDCARD/DCIM/c.jpg"),
            Source::Demo { .. } => panic!("demo"),
        }
    }

    #[test]
    fn paths_under_no_root_stay_absolute() {
        let roots = Roots::new("/lib").with("SDCARD", "/media/card");
        let line = encode_record(6, &photo("/somewhere/else/d.jpg"));
        let p = to_portable_with(&line, &roots).unwrap();
        assert!(p.outside_library);
        assert_eq!(p.line, line);
        assert_eq!(roots.portable_path("/somewhere/else/d.jpg"), None);
        assert_eq!(roots.local_path("@UNKNOWN/x.jpg"), None);
    }
}
