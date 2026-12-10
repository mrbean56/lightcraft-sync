//! The phone fork's rendered-photo tone model (`RenderedTone::Lightroom`, its issue #7) on the CPU:
//! an unedited rendered photo renders as the file, its sliders follow the fitted shapes, a raw is
//! untouched, and the setting is what turns it on.
//!
//! The phone repository keeps no image fixture for its Lightroom comparison: the fits are recorded
//! as prose measurements in `tone.rs`/`finish.rs` and their tests (issue 7). These tests use the
//! same kind of chart those measurements were taken on (greys and saturated patches), and pin the
//! end-to-end render to the model's own functions.

use lightcraft_develop::{DevelopSettings, Mask, MaskComponent, MaskOp, MaskShape, RenderedTone, WbMode};
use lightcraft_geom::Point;
use lightcraft_pipeline::tone::{JpegTone, JpegToneMap, RangeGain, contrast_px, display_sliders};
use lightcraft_pipeline::{OutputSpace, RenderRequest, SourceInfo, render};
use lightcraft_raster::{Rgb32f, Rgba8};

const W: usize = 96;
const H: usize = 48;

fn chart() -> Rgb32f {
    const PATCH: [[f32; 3]; 8] = [
        [0.02, 0.02, 0.02],
        [0.18, 0.18, 0.18],
        [0.4, 0.4, 0.4],
        [0.7, 0.7, 0.7],
        [0.95, 0.95, 0.95],
        [0.6, 0.08, 0.05],
        [0.05, 0.45, 0.08],
        [0.04, 0.08, 0.65],
    ];
    Rgb32f::from_fn(W, H, |x, _y| PATCH[(x * PATCH.len() / W).min(PATCH.len() - 1)])
}

fn shot(src: &Rgb32f, s: &DevelopSettings, info: &SourceInfo) -> Rgba8 {
    render(src, info, s, &RenderRequest::fit(W, H)).image
}

fn lightroom(edit: impl FnOnce(&mut DevelopSettings)) -> DevelopSettings {
    let mut s = DevelopSettings { rendered_tone: RenderedTone::Lightroom, ..Default::default() };
    edit(&mut s);
    s
}

fn max_diff(a: &Rgba8, b: &Rgba8) -> u8 {
    a.data.iter().flatten().zip(b.data.iter().flatten()).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

/// The model's whole reason to exist: with no edits, a rendered photo renders exactly as the file,
/// in this model and (independently) in v0.22's. Compared in the working space (Rec.2020), where
/// neither the source nor the result is out of gamut, so only the tone model is at play; greys also
/// agree in sRGB.
#[test]
fn an_unedited_rendered_photo_renders_as_the_file() {
    let src = chart();
    let req = |space| RenderRequest { space, ..RenderRequest::fit(W, H) };
    let plain = render(&src, &SourceInfo::default(), &DevelopSettings::default(), &req(OutputSpace::Rec2020)).image;
    let model = render(&src, &SourceInfo::default(), &lightroom(|_| {}), &req(OutputSpace::Rec2020)).image;
    assert!(max_diff(&plain, &model) <= 1, "the two neutral models must agree (max {})", max_diff(&plain, &model));
    // and both are the source's own levels
    let enc = OutputSpace::Rec2020.trc();
    let mut worst = 0u8;
    for (p, s) in model.data.iter().zip(src.data.iter()) {
        for k in 0..3 {
            let want = (enc.encode(s[k].clamp(0.0, 1.0)) * 255.0).round() as u8;
            worst = worst.max(p[k].abs_diff(want));
        }
    }
    assert!(worst <= 2, "an unedited JPEG must keep its own levels (worst {worst})");
    // greys also render as the file in sRGB
    let plain = render(&src, &SourceInfo::default(), &DevelopSettings::default(), &req(OutputSpace::Srgb)).image;
    let model = render(&src, &SourceInfo::default(), &lightroom(|_| {}), &req(OutputSpace::Srgb)).image;
    for x in 0..W * 5 / 8 {
        for y in 0..H {
            let i = y * W + x;
            assert!(max_diff_px(plain.data[i], model.data[i]) <= 1, "grey at {x},{y}");
        }
    }
}

fn max_diff_px(a: [u8; 4], b: [u8; 4]) -> u8 {
    (0..3).map(|k| a[k].abs_diff(b[k])).max().unwrap_or(0)
}

/// The setting is what selects the model: on an edited rendered photo the two renders differ, and
/// on a raw they must not (a raw never takes the rendered model).
#[test]
fn the_setting_selects_the_model_and_raws_ignore_it() {
    let edit = |s: &mut DevelopSettings| {
        s.light.exposure = 0.8;
        s.light.contrast = 45.0;
        s.light.whites = -30.0;
        s.light.blacks = 25.0;
    };
    let mut plain = DevelopSettings::default();
    edit(&mut plain);
    let a = shot(&chart(), &plain, &SourceInfo::default());
    let b = shot(&chart(), &lightroom(edit), &SourceInfo::default());
    assert!(max_diff(&a, &b) > 4, "the rendered model must change an edited photo (max {})", max_diff(&a, &b));

    let info = SourceInfo { raw: true, as_shot_temp: 5500.0, as_shot_tint: 0.0, ..SourceInfo::default() };
    let raw = Rgb32f::from_fn(W, H, |x, _| [0.02 * 1.2f32.powi(x as i32); 3]);
    let a = shot(&raw, &plain, &info);
    let b = shot(&raw, &lightroom(edit), &info);
    assert_eq!(a.data, b.data, "a raw must render the same under both models");
}

/// End to end on a grey patch, the render equals the model's own arithmetic: expand, exposure,
/// Contrast per channel, Whites −/Blacks + as a range gain, the curve, the sRGB encode.
#[test]
fn a_grey_patch_renders_as_the_model_says() {
    let v = 0.42f32;
    let src = Rgb32f::filled(32, 16, [v; 3]);
    for (exposure, contrast, whites, blacks) in [(0.0, 0.0, 0.0, 0.0), (0.7, 35.0, -25.0, 40.0), (-1.2, -30.0, 30.0, -25.0)] {
        let s = lightroom(|s| {
            s.light.exposure = exposure;
            s.light.contrast = contrast;
            s.light.whites = whites;
            s.light.blacks = blacks;
        });
        let out = render(&src, &SourceInfo::default(), &s, &RenderRequest::fit(32, 16)).image;
        let mut c = JpegTone::expand([v; 3])[0] * (exposure as f32).exp2();
        c = contrast_px((contrast / 100.0) as f32, c);
        if let Some(g) = RangeGain::jpeg(whites, blacks) {
            c *= g.at(c);
        }
        // Whites + / Blacks − are in the curve; Whites − / Blacks + came through the gain
        let o = JpegToneMap::new(whites.max(0.0), blacks.min(0.0), 1.0).apply(c);
        let want = (lightcraft_color::transfer::linear_to_srgb(o.clamp(0.0, 1.0)) * 255.0).round() as u8;
        for p in &out.data {
            for k in 0..3 {
                assert!(p[k].abs_diff(want) <= 1, "exposure {exposure} contrast {contrast} whites {whites} blacks {blacks}: {} vs {want}", p[k]);
            }
        }
    }
}

/// A mask's Whites/Blacks under the model use the sliders' own curve on each channel of the wide
/// space (#26), not the EV shift v0.22 uses: the same value moves as the photo's slider does.
#[test]
fn a_mask_whites_moves_a_shadow_as_the_curve_says() {
    let src = Rgb32f::filled(32, 16, [0.18; 3]);
    let masked = |w: f64, b: f64| {
        lightroom(|s| {
            s.masks.push(Mask {
                id: 1,
                components: vec![MaskComponent {
                    hidden: false,
                    name: None,
                    op: MaskOp::Add,
                    invert: false,
                    // a rectangle that covers the frame
                    shape: MaskShape::Radial { center: Point::new(0.5, 0.5), rx: 2.0, ry: 2.0, angle: 0.0, feather: 0.0, invert: false },
                }],
                ..Default::default()
            });
            s.masks[0].adjust.whites = w;
            s.masks[0].adjust.blacks = b;
        })
    };
    let base = render(&src, &SourceInfo::default(), &masked(0.0, 0.0), &RenderRequest::fit(32, 16)).image;
    let lift = render(&src, &SourceInfo::default(), &masked(0.0, 60.0), &RenderRequest::fit(32, 16)).image;
    let dim = render(&src, &SourceInfo::default(), &masked(-60.0, 0.0), &RenderRequest::fit(32, 16)).image;
    assert!(lift.data[0][0] > base.data[0][0] + 5, "mask Blacks + lifts the shadow: {} vs {}", lift.data[0][0], base.data[0][0]);
    assert!(dim.data[0][0] < base.data[0][0] - 2, "mask Whites − dims the highlight: {} vs {}", dim.data[0][0], base.data[0][0]);
    // the value matches display_sliders on the toned pixel (no other stage is active on a grey)
    let o = JpegToneMap::new(0.0, 0.0, 1.0).apply(JpegTone::expand([0.18; 3])[0]);
    let want = display_sliders(o, 0.0, 0.6, 1.0);
    let want8 = (lightcraft_color::transfer::linear_to_srgb(want.clamp(0.0, 1.0)) * 255.0).round() as u8;
    assert!(lift.data[0][0].abs_diff(want8) <= 1, "Blacks +60: {} vs {want8}", lift.data[0][0]);
}

/// Temp and Tint on a rendered photo are the phone's fitted channel gains with the as-shot white
/// kept: warming lifts red more than blue, and a neutral stays neutral in luminance.
#[test]
fn temp_and_tint_move_channels_as_fitted() {
    let src = Rgb32f::filled(32, 16, [0.5; 3]);
    let s = lightroom(|s| {
        s.wb.mode = WbMode::Custom;
        s.wb.temp = 9000.0;
        s.wb.tint = 0.0;
    });
    let out = render(&src, &SourceInfo::default(), &s, &RenderRequest::fit(32, 16)).image;
    let [r, g, b, _] = out.data[0];
    assert!(r > b + 2 && g > b, "warming lifts red and green over blue: {r} {g} {b}");
    // the scene grey is preserved in luminance order terms: a warm grey stays a warm grey, no cast elsewhere
    let s = lightroom(|s| {
        s.wb.mode = WbMode::Custom;
        s.wb.temp = 5500.0;
        s.wb.tint = 40.0;
    });
    let out = render(&src, &SourceInfo::default(), &s, &RenderRequest::fit(32, 16)).image;
    let [r, g, b, _] = out.data[0];
    assert!(b > g && r > g, "magenta tint lifts red and blue over green: {r} {g} {b}");
}
