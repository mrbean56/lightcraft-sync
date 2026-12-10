//! The global tone map: scene luminance → display-linear luminance, backed by `craft_develop::tone`.
//!
//! [`RenderedTone`]'s `Lightroom` model adds the phone fork's rendered-photo tone (its issue #7),
//! ported from `lightcraft-android`'s `crates/pipeline/src/tone.rs`: [`JpegTone`] puts a rendered
//! (display-referred) photo onto a scene scale, [`Wide`] is the per-channel space its curve is
//! applied in, [`contrast_ev`] and [`RangeGain`] are its Contrast and Whites/Blacks, and
//! [`display_sliders`] is the same Whites/Blacks shape for a mask (#26). See `TONE-PORT.md`.

use lightcraft_develop::{DevelopSettings, RenderedTone};

pub use craft_develop::tone::{CHROMA_N, CameraTone, GENERIC_KNEE_STOPS, GREY, LUT_MAX_EV, LUT_MIN_EV, LUT_N, ROLLOFF_STOPS, ToneMap};

/// Scene EV over grey where an HDR render starts lifting highlights above the SDR curve (the
/// private `craft_develop::tone::HDR_FROM_EV`, kept equal: the rendered model's maps must lift the
/// same way).
const HDR_FROM_EV: f32 = 1.5;

/// Whether `s` asks for the phone fork's [`RenderedTone::Lightroom`] model on this source. Raws
/// never take it ([`RenderedTone::for_source`]).
pub fn lightroom_rendered(raw: bool, s: &DevelopSettings) -> bool {
    s.rendered_tone.for_source(raw) == RenderedTone::Lightroom
}

/// The default raw tone curve ([`ToneMap::new`] at neutral settings) as camera-curve knots, about 1/3 EV apart
/// from 8 EV below grey to just under display white: for a camera look that knows a photo's colour but not its tone.
pub fn default_raw_camera_tone() -> Option<CameraTone> {
    const FROM_EV: f32 = -8.0;
    const TO_EV: f32 = 2.6;
    let map = ToneMap::new(0.0, 0.0, 0.0);
    CameraTone::new(std::array::from_fn(|i| {
        let x = GREY * 2f32.powf(FROM_EV + (TO_EV - FROM_EV) * i as f32 / 31.0);
        [x, map.apply(x)]
    }))
}

/// The scene scale rendered (non-raw) photos are developed on, as a raw is. A decoded JPEG's
/// display-linear luminance is expanded onto it ([`JpegTone::to_scene`]: display grey stays at
/// [`GREY`], display white lands about 3.5 EV above), the develop works there (white balance,
/// exposure, the local tools), and [`JpegToneMap`] brings the result back with the forward curve,
/// so a photo with no edits comes out unchanged. The curve is a smooth shoulder,
/// `y = ((1 + k)·u / (u + k))^q` with `u = (S / scale)^p`: exposure then rolls highlights off into
/// white instead of clipping them, and white balance moves tones as far as the rendered photo's
/// own curve allows. Its three numbers were fitted (issue 7) to how far edits move tones in
/// Lightroom's output, measured on our own test chart; no curve or table is taken from it. Above
/// [`JpegTone::TOP_Y`] the inverse goes on as a gentler power law: the shoulder's own inverse
/// climbs so steeply into white that Exposure −2 left white at 225 where Lightroom shows 198.
pub struct JpegTone;

impl JpegTone {
    const P: f32 = 2.1634;
    const K: f32 = 0.0322;
    const Q: f32 = 0.6142;
    /// Display-linear level (8-bit 243) above which the inverse is `S = S(TOP_Y)·(y / TOP_Y)^TOP_SLOPE`.
    const TOP_Y: f32 = 0.8963;
    const TOP_SLOPE: f32 = 4.49;

    /// The shape's three numbers (`p`, `k`, `q`), its scale, and the top's level, scene value and
    /// slope, for the GPU.
    pub fn params() -> [f32; 7] {
        [Self::P, Self::K, Self::Q, Self::scale(), Self::TOP_Y, Self::top_scene(), Self::TOP_SLOPE]
    }

    /// The shoulder's scene unit (`u = 1`).
    pub fn scale() -> f32 {
        GREY / Self::unit_scene(GREY)
    }

    /// The scene value of display white.
    pub fn white() -> f32 {
        Self::to_scene(1.0)
    }

    fn top_scene() -> f32 {
        Self::unit_scene(Self::TOP_Y) * Self::scale()
    }

    /// The inverse on a white = 1 scale.
    fn unit_scene(y: f32) -> f32 {
        let r = y.clamp(0.0, 1.0).powf(1.0 / Self::Q);
        let u = Self::K * r / (1.0 + Self::K - r).max(1e-6);
        u.powf(1.0 / Self::P)
    }

    /// Display-linear luminance (0..=1) → scene luminance.
    pub fn to_scene(y: f32) -> f32 {
        if y.is_nan() || y <= 0.0 {
            0.0
        } else if y <= Self::TOP_Y {
            Self::unit_scene(y) * Self::scale()
        } else {
            Self::top_scene() * (y.min(1.0) / Self::TOP_Y).powf(Self::TOP_SLOPE)
        }
    }

    /// Scene luminance → display-linear luminance (white and beyond: 1).
    pub fn to_display(s: f32) -> f32 {
        if s.is_nan() || s <= 0.0 {
            return 0.0;
        }
        let top = Self::top_scene();
        if s > top {
            return (Self::TOP_Y * (s / top).powf(1.0 / Self::TOP_SLOPE)).min(1.0);
        }
        let u = (s / Self::scale()).min(1.0).powf(Self::P);
        ((1.0 + Self::K) * u / (u + Self::K)).powf(Self::Q)
    }

    /// A display-linear Rec.2020 pixel on the scene scale: each of its channels in the [`wide`] space
    /// through the curve's inverse (the finish tones them back the same way), so a grey stays grey.
    pub fn expand(c: [f32; 3]) -> [f32; 3] {
        let w = wide();
        w.from_wide(w.to_wide(c).map(Self::to_scene))
    }
}

/// Linear Rec.2020 ↔ the wide RGB space a rendered photo is toned in channel by channel: ProPhoto's
/// primaries with Rec.2020's white (Bradford). A tone curve on each of these channels, as raw
/// developers apply theirs, fades bright colours towards white yet keeps a saturated colour
/// saturated, where a luminance curve can do only one of the two; on a grey it is the luminance
/// curve. Chosen (issue 7) because it halves the colour error of Temp, Exposure and Contrast against
/// Lightroom's output on our test chart (Rec.2020 or sRGB primaries do worse).
pub struct Wide {
    to: [[f32; 3]; 3],
    from: [[f32; 3]; 3],
}

impl Wide {
    pub fn to_wide(&self, c: [f32; 3]) -> [f32; 3] {
        mul3(&self.to, c)
    }

    pub fn from_wide(&self, c: [f32; 3]) -> [f32; 3] {
        mul3(&self.from, c)
    }

    /// Both matrices (Rec.2020 → wide, wide → Rec.2020), row-major, for the GPU.
    pub fn words(&self) -> [f32; 18] {
        let mut out = [0.0; 18];
        for (o, v) in out.iter_mut().zip(self.to.iter().chain(&self.from).flatten()) {
            *o = *v;
        }
        out
    }
}

pub fn wide() -> &'static Wide {
    static WIDE: std::sync::OnceLock<Wide> = std::sync::OnceLock::new();
    WIDE.get_or_init(|| {
        use lightcraft_color::{PROPHOTO, REC2020};
        Wide { to: REC2020.to_space(&PROPHOTO).to_f32(), from: PROPHOTO.to_space(&REC2020).to_f32() }
    })
}

fn mul3(m: &[[f32; 3]; 3], c: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * c[0] + m[0][1] * c[1] + m[0][2] * c[2],
        m[1][0] * c[0] + m[1][1] * c[1] + m[1][2] * c[2],
        m[2][0] * c[0] + m[2][1] * c[1] + m[2][2] * c[2],
    ]
}

fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The [`JpegTone`] curve as a scene-luminance table (`LUT_N` entries over `LUT_MIN_EV..LUT_MAX_EV`
/// around grey, like [`ToneMap`]), with Whites + and Blacks − on top, and an HDR render's lift past
/// `HDR_FROM_EV`. Identity at neutral settings: an unedited rendered photo renders exactly as the
/// file. Contrast is *not* in it: it is a per-channel shift before the map ([`contrast_ev`]).
#[derive(Clone, Debug)]
pub struct JpegToneMap {
    lut: Vec<f32>,
}

impl JpegToneMap {
    pub fn new(whites: f64, blacks: f64, peak: f32) -> JpegToneMap {
        let peak = if peak.is_finite() { peak.max(1.0) } else { 1.0 };
        let (w, b) = ((whites / 100.0) as f32, (blacks / 100.0) as f32);
        let white_ev = (JpegTone::white() / GREY).log2();
        let top = (white_ev - 1.6 * (whites as f32 / 100.0) + peak.log2() + 1.0).max(HDR_FROM_EV + 0.5);
        let lut = (0..LUT_N)
            .map(|i| {
                let ev = LUT_MIN_EV + (LUT_MAX_EV - LUT_MIN_EV) * i as f32 / (LUT_N - 1) as f32;
                let y = JpegTone::to_display(GREY * 2f32.powf(ev));
                let o = display_sliders(y, w, b, 1.0);
                if peak > 1.0 { (o + (peak - 1.0) * smooth(HDR_FROM_EV, top, ev)).clamp(0.0, peak) } else { o }
            })
            .collect();
        JpegToneMap { lut }
    }

    /// The table (`LUT_N` entries over `LUT_MIN_EV..LUT_MAX_EV`), for the GPU.
    pub fn lut(&self) -> &[f32] {
        &self.lut
    }

    /// Scene luminance → display-linear luminance (the same interpolation as [`ToneMap::apply`]).
    #[inline]
    pub fn apply(&self, y: f32) -> f32 {
        if y <= 0.0 {
            return 0.0;
        }
        let ev = (y / GREY).log2();
        let f = ((ev - LUT_MIN_EV) / (LUT_MAX_EV - LUT_MIN_EV)).clamp(0.0, 1.0) * (LUT_N - 1) as f32;
        let i = (f as usize).min(LUT_N - 2);
        let t = f - i as f32;
        let v = self.lut[i] + (self.lut[i + 1] - self.lut[i]) * t;
        if ev < LUT_MIN_EV { v * (y / (GREY * 2f32.powf(LUT_MIN_EV))) } else { v }
    }
}

/// Whites − and Blacks + on a rendered photo (issue 7). Lightroom's act like an exposure that
/// follows the pixel's brightness, before the photo's curve: a colour keeps its hue and
/// saturation as it dims or lifts, where toning each channel drifted a saturated one towards its
/// primaries (a red's green and blue sank, a violet turned purple). A gain per [`LUT_N`] steps of
/// scene EV around grey (as [`ToneMap::apply`]) that takes a grey there to where
/// [`display_sliders`] puts it, so greys move exactly as the curve's own sliders do. Whites + and
/// Blacks − stay in the curve ([`JpegToneMap`]): spreading each channel matches Lightroom's colours
/// better there.
#[derive(Clone, Debug)]
pub struct RangeGain {
    lut: Vec<f32>,
}

impl RangeGain {
    /// The gain for a rendered photo's Whites and Blacks (−100…100): `None` unless one of them
    /// narrows the range (Whites < 0, Blacks > 0).
    pub fn jpeg(whites: f64, blacks: f64) -> Option<RangeGain> {
        let (w, b) = (whites.min(0.0), blacks.max(0.0));
        if w == 0.0 && b == 0.0 {
            return None;
        }
        let (wf, bf) = ((w / 100.0) as f32, (b / 100.0) as f32);
        let white = JpegTone::white();
        let lut = (0..LUT_N)
            .map(|i| {
                let ev = LUT_MIN_EV + (LUT_MAX_EV - LUT_MIN_EV) * i as f32 / (LUT_N - 1) as f32;
                // past display white the curve can't tell scene values apart: they keep white's gain
                let s = (GREY * 2f32.powf(ev)).min(white);
                JpegTone::to_scene(display_sliders(JpegTone::to_display(s), wf, bf, 1.0)) / s
            })
            .collect();
        Some(RangeGain { lut })
    }

    /// The table (`LUT_N` entries over `LUT_MIN_EV..LUT_MAX_EV`), for the GPU.
    pub fn lut(&self) -> &[f32] {
        &self.lut
    }

    /// The gain for a pixel of scene luminance `y` (held at the table's ends).
    #[inline]
    pub fn at(&self, y: f32) -> f32 {
        let ev = if y > 0.0 { (y / GREY).log2() } else { LUT_MIN_EV };
        let f = ((ev - LUT_MIN_EV) / (LUT_MAX_EV - LUT_MIN_EV)).clamp(0.0, 1.0) * (LUT_N - 1) as f32;
        let i = (f as usize).min(LUT_N - 2);
        let t = f - i as f32;
        self.lut[i] + (self.lut[i + 1] - self.lut[i]) * t
    }
}

/// Whites `w` and Blacks `b` (−1…1) on a display-linear value `y`: the shape a rendered photo's
/// and a mask's Whites/Blacks have (issue #26), for a value at a time. Identity with both at 0;
/// values above SDR white roll off towards `peak` (1 = SDR).
pub fn display_sliders(y: f32, w: f32, b: f32, peak: f32) -> f32 {
    if y.is_nan() || y <= 0.0 {
        return 0.0;
    }
    // Neutral sliders are the identity up to white: the SDR shoulder below would pull 1.0 down to
    // 0.9875 (8-bit 255 to 254), so it only shapes an edited curve.
    let neutral = w == 0.0 && b == 0.0;
    let mut p = y.powf(1.0 / 2.2);
    // Blacks and Whites (issue 7), shapes of our own whose few numbers were fitted to how far
    // Lightroom's sliders move the greys of our test chart. Blacks −: the black point moves up
    // (a soft toe) and the rest stretches back to white; +: the shadows lift, black stays black.
    if b < 0.0 {
        let bp = 0.2078 * (-b).powf(2.2152);
        let soft = |v: f32| 0.5 * (v + (v * v + 0.0004).sqrt()) - 0.01;
        p = (soft((p - bp) / (1.0 - bp)) / soft(1.0)).max(0.0);
    } else if b > 0.0 {
        let q = p.min(1.0);
        p += 0.535 * b * q * (1.0 - q) * (1.0 - q);
    }
    // Whites +: the mid-tones and highlights brighten towards white; −: the upper tones dim
    if w > 0.0 {
        p *= 1.0 + 0.4469 * w * smooth(0.0209, 0.4361, p);
    } else if w < 0.0 {
        p *= 1.0 + 0.0982 * w * smooth(0.2, 0.6, p);
    }
    let mut o = p.max(0.0).powf(2.2);
    // short shoulder (SDR, edited curves): slope 1 at 0.95, reaching 1.0 at 1.05
    if peak > 1.0 && o > 0.95 {
        // exponential shoulder: slope 1 at 0.95, asymptote at `peak`
        let r = peak - 0.95;
        o = 0.95 + r * (1.0 - (-(o - 0.95) / r).exp());
    } else if o > 0.95 && !neutral {
        let d = (o - 0.95).min(0.1);
        o = 0.95 + d - d * d / 0.2;
    }
    o.clamp(0.0, peak)
}

/// Contrast (`c` in −1..=1) as a shift in scene EV, applied to each channel before the tone map, so
/// that raising it also spreads a colour's channels apart and lowering it draws them together, as
/// Lightroom's does. A soft S around a pivot ~0.6 EV above grey that reaches further into the shadows
/// than into the highlights: a shape of our own whose numbers were fitted (issue 7) to how far
/// Lightroom's Contrast moves the greys of our test chart. Raised, it crushes the shadows much harder
/// than it lifts the highlights; lowered, it flattens both ends. Its slope stays above −1, so the
/// curve never folds back.
pub fn contrast_ev(c: f32, ev: f32) -> f32 {
    if c == 0.0 {
        return 0.0;
    }
    // pivot, slope at the pivot, the furthest shift below and above it
    let (pivot, k, below, above) = if c > 0.0 { (0.654, 0.658, 3.137, 0.664) } else { (0.615, 0.439, 1.167, 0.399) };
    let x = ev - pivot;
    let reach = if x < 0.0 { below } else { above };
    c * reach * (k * x / reach).tanh()
}

/// [`contrast_ev`] (`c` in −1…1) on one scene-linear channel `v`.
#[inline]
pub fn contrast_px(c: f32, v: f32) -> f32 {
    if c == 0.0 || v <= 0.0 { v } else { v * contrast_ev(c, (v / GREY).log2()).exp2() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_raw_camera_tone_follows_the_default_tone_curve() {
        let (camera, default) = (default_raw_camera_tone().unwrap(), ToneMap::new(0.0, 0.0, 0.0));
        for ev in [-8.0f32, -6.0, -4.0, -2.0, -1.0, 0.0, 1.0, 2.0, 2.5] {
            let y = GREY * 2f32.powf(ev);
            let (a, b) = (camera.apply(y), default.apply(y));
            assert!((a - b).abs() <= 0.01 * b.max(0.01), "{ev} EV: {a} vs {b}");
        }
    }

    /// A rendered photo's model is a no-op at neutral settings: the expansion's inverse is the curve,
    /// so an unedited JPEG renders as the file (this is the whole point of the model).
    #[test]
    fn jpeg_tone_is_the_identity_at_neutral_settings() {
        let map = JpegToneMap::new(0.0, 0.0, 1.0);
        for i in 1..=255 {
            let y = i as f32 / 255.0;
            let s = JpegTone::to_scene(y);
            let back = map.apply(s);
            assert!((back - y).abs() < 4e-3, "8-bit {i}: {back} vs {y}");
        }
        assert_eq!(map.apply(0.0), 0.0);
        assert!(map.apply(JpegTone::white() * 4.0) > 0.999);
        // display grey stays scene grey, white lands about 3.5 EV up
        assert!((JpegTone::to_scene(GREY) - GREY).abs() < 1e-5);
        let white_ev = (JpegTone::white() / GREY).log2();
        assert!((3.0..4.0).contains(&white_ev), "{white_ev} EV");
        // expansion is reversible on greys and monotone per channel
        assert!((JpegTone::to_display(JpegTone::to_scene(0.42)) - 0.42).abs() < 1e-4);
    }

    #[test]
    fn wide_round_trips_colours_and_keeps_grey_grey() {
        let w = wide();
        for c in [[0.18, 0.18, 0.18], [0.5, 0.2, 0.05], [0.02, 0.03, 0.9], [0.0, 0.0, 0.0]] {
            let back = w.from_wide(w.to_wide(c));
            for k in 0..3 {
                assert!((back[k] - c[k]).abs() < 2e-5, "{c:?}: {back:?}");
            }
        }
        let g = w.to_wide([0.3, 0.3, 0.3]);
        assert!((g[0] - g[1]).abs() < 1e-6 && (g[1] - g[2]).abs() < 1e-6, "a grey stays grey: {g:?}");
    }

    /// Issue 7: a rendered photo's Whites − / Blacks + act as a gain before its curve, and move its
    /// greys exactly where the curve with them did.
    #[test]
    fn range_gain_moves_greys_as_the_curve_did() {
        assert!(RangeGain::jpeg(0.0, 0.0).is_none() && RangeGain::jpeg(60.0, -40.0).is_none());
        for (w, b) in [(-100.0, 0.0), (0.0, 100.0), (-50.0, 30.0)] {
            let gain = RangeGain::jpeg(w, b).unwrap();
            let (before, after) = (JpegToneMap::new(w, b, 1.0), JpegToneMap::new(0.0, 0.0, 1.0));
            for ev in [-6.0f32, -3.0, -1.0, 0.0, 1.0, 2.0, 3.0] {
                let s = GREY * ev.exp2();
                let (want, got) = (before.apply(s), after.apply(s * gain.at(s)));
                assert!((want - got).abs() < 0.004, "Whites {w} Blacks {b} at {ev} EV: {got} vs {want}");
            }
            // past white the gain holds: over-exposed pixels dim (or lift) as white does
            assert_eq!(gain.at(JpegTone::white() * 4.0), gain.at(JpegTone::white() * 64.0));
        }
        // Whites − dims the highlights, Blacks + lifts the shadows
        assert!(RangeGain::jpeg(-100.0, 0.0).unwrap().at(GREY * 8.0) < 0.9);
        assert!(RangeGain::jpeg(0.0, 100.0).unwrap().at(GREY / 16.0) > 1.2);
    }

    /// Contrast pivots a little above grey: + darkens grey and brightens what's above the pivot,
    /// − the reverse, and neither folds the curve back.
    #[test]
    fn contrast_is_monotone_per_channel_and_neutral_at_zero() {
        assert_eq!(contrast_px(0.0, 0.3), 0.3);
        assert!(contrast_ev(0.6, 0.0) < 0.0 && contrast_ev(0.6, (1.0f32 / GREY).log2()) > 0.0);
        assert!(contrast_ev(-0.6, 0.0) > 0.0 && contrast_ev(-0.6, (1.0f32 / GREY).log2()) < 0.0);
        for c in [-1.0f32, 1.0] {
            let mut prev = f32::MIN;
            for i in 0..2000 {
                let ev = -14.0 + i as f32 * 0.012;
                let out = ev + contrast_ev(c, ev);
                assert!(out > prev, "{c} at {ev}");
                prev = out;
            }
        }
        // per channel: a saturated colour's channels move apart with +, together with −
        let (up, down) = (0.4f32, -0.4f32);
        let (a, b) = (contrast_px(up, 0.1), contrast_px(up, 0.02));
        assert!((a / b) > (0.1 / 0.02), "+ spreads the channels");
        let (a, b) = (contrast_px(down, 0.1), contrast_px(down, 0.02));
        assert!((a / b) < (0.1 / 0.02), "− draws them together");
    }

    #[test]
    fn display_sliders_are_identity_at_neutral_and_move_the_right_way() {
        for i in 1..=100 {
            let y = i as f32 / 100.0;
            assert!((display_sliders(y, 0.0, 0.0, 1.0) - y).abs() < 1e-3, "{y}");
        }
        assert!(display_sliders(0.5, 0.6, 0.0, 1.0) > 0.5);
        assert!(display_sliders(0.5, -0.6, 0.0, 1.0) < 0.5);
        assert!(display_sliders(0.05, 0.0, 0.6, 1.0) > 0.05);
        assert!(display_sliders(0.05, 0.0, -0.6, 1.0) < 0.05);
        // edited curves keep their short shoulder; neutral settings do not
        assert!(display_sliders(1.0, -0.1, 0.0, 1.0) < 0.999);
        // hostile values stay finite and bounded
        for y in [f32::NAN, f32::INFINITY, -1.0, 0.0, 1e30] {
            for (w, b) in [(0.0, 0.0), (1.0, -1.0), (-1.0, 1.0)] {
                let o = display_sliders(y, w, b, 1.0);
                assert!(o.is_finite() && (0.0..=1.0).contains(&o), "{y} {w} {b}: {o}");
            }
        }
    }

    /// `rendered_tone` is the switch, and a raw never takes the model.
    #[test]
    fn the_setting_selects_the_model_for_rendered_sources_only() {
        let mut s = DevelopSettings::default();
        assert!(!lightroom_rendered(false, &s) && !lightroom_rendered(true, &s));
        s.rendered_tone = RenderedTone::Lightroom;
        assert!(lightroom_rendered(false, &s));
        assert!(!lightroom_rendered(true, &s));
    }
}
