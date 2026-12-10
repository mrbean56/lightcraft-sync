//! Frozen v0.22 renders: with `rendered_tone` absent (the default), every render must stay
//! bit-identical to LightCraft v0.22.0 — the compatibility promise of the tone-model port. The
//! constants below were produced by the pristine v0.22.0 sources (commit 84fad67b6) through this
//! very test; a mismatch means the default path moved and existing edits would change.
//!
//! All inputs are procedural. Nothing here touches the phone's model (that lives in
//! `rendered_tone.rs`), so this file must keep compiling against pristine v0.22.

use lightcraft_develop::{DevelopSettings, Mask, MaskComponent, MaskOp, MaskShape, Treatment, WbMode};
use lightcraft_geom::Point;
use lightcraft_pipeline::{RenderRequest, SourceInfo, render};
use lightcraft_raster::Rgb32f;

const W: usize = 96;
const H: usize = 48;

/// A decoded JPEG/PNG-like source: display-referred Rec.2020, 0..1, greys and saturated patches.
fn rendered_chart() -> Rgb32f {
    const PATCH: [[f32; 3]; 8] = [
        [0.05, 0.05, 0.05],
        [0.18, 0.18, 0.18],
        [0.4, 0.4, 0.4],
        [0.7, 0.7, 0.7],
        [0.95, 0.95, 0.95],
        [0.6, 0.08, 0.05],
        [0.05, 0.45, 0.08],
        [0.04, 0.08, 0.65],
    ];
    Rgb32f::from_fn(W, H, |x, y| {
        let p = PATCH[(x * PATCH.len() / W).min(PATCH.len() - 1)];
        // a little texture and a soft sky gradient so every stage has something to do
        let t = 0.97 + 0.06 * (((x * 7 + y * 13) % 5) as f32 / 4.0);
        let v = if y < H / 4 { p.map(|c| c * 0.15 + (x as f32 / W as f32) * 0.8) } else { p };
        v.map(|c| (c * t).clamp(0.0, 1.0))
    })
}

/// A scene-linear raw-like source: greys and colours over about 12 stops, plus a bright highlight.
fn raw_chart() -> Rgb32f {
    Rgb32f::from_fn(W, H, |x, y| {
        let e = -6.0 + 9.0 * x as f32 / W as f32;
        let g = 0.18 * e.exp2();
        let hue = [1.35, 0.9, 0.55][(y * 3 / H).min(2)];
        [g * hue, g, g / hue]
    })
}

/// An edit that exercises the tone map, the local tone, a mask's Whites/Blacks/Contrast, the
/// output gamut and the display curves.
fn edited() -> DevelopSettings {
    let mut s = DevelopSettings::default();
    s.light.exposure = 0.6;
    s.light.contrast = 42.0;
    s.light.whites = 25.0;
    s.light.blacks = -18.0;
    s.light.highlights = -55.0;
    s.light.shadows = 40.0;
    s.effects.clarity = 25.0;
    (s.wb.mode, s.wb.temp, s.wb.tint) = (WbMode::Custom, 7200.0, 12.0);
    s.treatment = Treatment::Color;
    s.masks.push(Mask {
        id: 1,
        components: vec![MaskComponent {
            hidden: false,
            name: None,
            op: MaskOp::Add,
            invert: false,
            shape: MaskShape::Radial { center: Point::new(0.5, 0.5), rx: 0.4, ry: 0.3, angle: 0.0, feather: 60.0, invert: false },
        }],
        ..Default::default()
    });
    s.masks[0].adjust.whites = 40.0;
    s.masks[0].adjust.blacks = -35.0;
    s.masks[0].adjust.contrast = 30.0;
    s
}

/// A raw source's settings (a camera-tone-free raw, so the v0.22 rolloff curve is used).
fn raw_edit() -> DevelopSettings {
    let mut s = edited();
    s.wb = Default::default();
    s.spots.clear();
    s.light.contrast = 30.0;
    s.light.whites = -20.0;
    s.light.blacks = 15.0;
    s
}

fn hash(image: &lightcraft_raster::Rgba8) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in image.data.iter().flatten() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn shot(src: &Rgb32f, s: &DevelopSettings) -> lightcraft_raster::Rgba8 {
    render(src, &SourceInfo::default(), s, &RenderRequest::fit(W, H)).image
}

const RENDERED_DEFAULT: u64 = 0x7b7db889cccd9ae4;
const RENDERED_EDITED: u64 = 0x9d3167ce5adcd694;
const RAW_EDITED: u64 = 0x10f29868ec3890db;

#[test]
fn v022_rendered_default_is_frozen() {
    let got = hash(&shot(&rendered_chart(), &DevelopSettings::default()));
    assert_eq!(got, RENDERED_DEFAULT, "the default rendered-photo path moved from v0.22 (hash {got:#x})");
}

#[test]
fn v022_rendered_edited_is_frozen() {
    let got = hash(&shot(&rendered_chart(), &edited()));
    assert_eq!(got, RENDERED_EDITED, "edited rendered photos moved from v0.22 (hash {got:#x})");
}

#[test]
fn v022_raw_edited_is_frozen() {
    let info = SourceInfo { raw: true, as_shot_temp: 5500.0, as_shot_tint: 5.0, ..SourceInfo::default() };
    let got = hash(&render(&raw_chart(), &info, &raw_edit(), &RenderRequest::fit(W, H)).image);
    assert_eq!(got, RAW_EDITED, "raw photos moved from v0.22 (hash {got:#x})");
}
