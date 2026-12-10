//! Read-only mode (the sync client's replica guard): `Catalog::apply` refuses edits, replay and
//! the replicated path do not.

use crate::{Catalog, CatalogError, ColorLabel, Op, Photo, PhotoId, Source};

fn op() -> Op {
    Op::SetLabelName { label: ColorLabel::Red, name: Some("Warm".into()) }
}

#[test]
fn a_read_only_catalog_refuses_local_edits_but_takes_records_and_replays() {
    let mut c = Catalog::new();
    c.apply(op()).unwrap();
    c.set_read_only(true);
    assert!(c.is_read_only());
    assert_eq!(c.apply(op()), Err(CatalogError::ReadOnly));
    // the replicated path (another device's record) goes through
    c.apply_replicated(Op::SetLabelName { label: ColorLabel::Blue, name: Some("Cool".into()) }).unwrap();
    // so does the replay of a saved log
    c.replay_op(op()).unwrap();
    c.set_read_only(false);
    c.apply(op()).unwrap();
}

#[test]
fn a_read_only_catalog_compares_equal_to_a_writable_one() {
    let mut a = Catalog::new();
    let id = a.alloc_photo_id();
    a.apply(Op::AddPhoto { photo: Box::new(Photo::new(id, Source::File { path: "/a.jpg".into() }, "a.jpg", "JPEG", 1, 1, "t")) }).unwrap();
    let mut b = a.clone();
    b.set_read_only(true);
    assert_eq!(a, b);
    let _ = PhotoId(0);
}
