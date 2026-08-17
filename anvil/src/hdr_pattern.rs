//! HDR test patterns, for eyeballing whether the output is really in PQ.
//!
//! Enable with `ANVIL_HDR_PATTERN=1`, then cycle patterns with **Super+P**
//! (Super+Shift+P goes backwards). The current pattern is logged each time.
//!
//! The patches are solid colours written straight into the scanout buffer, so
//! they bypass the texture colour-conversion path on purpose: what you see is
//! the encoding the sink is actually handed, not the result of a shader
//! conversion. That makes these a check on the *output* half of the pipeline.
//!
//! Because the framebuffer is PQ-encoded when the output is in HDR, a code
//! value maps to an absolute luminance — PQ is defined against a fixed
//! 10000 cd/m² peak — so these patterns can be labelled in real nits.
//!
//! If the display claims HDR but the ramp looks like a plain grey wedge that
//! blows out to white a third of the way across, the sink is being fed sRGB
//! and the connector metadata did not take effect.

use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use smithay::{
    backend::renderer::{
        Color32F,
        element::{
            Kind,
            solid::{SolidColorBuffer, SolidColorRenderElement},
        },
    },
    utils::{
        Logical, Point, Size,
        color::{ImageDescription, TransferFunction},
    },
};

/// Absolute luminances for the staircase, in cd/m².
///
/// 203 is the reference white ITU picked for HDR graphics; 100 is the
/// traditional SDR diffuse white. Most consumer panels clip between 400 and
/// 1500, and where the steps stop getting brighter is the panel's real peak.
const STAIRCASE_NITS: &[f32] = &[1.0, 10.0, 100.0, 203.0, 400.0, 1000.0, 2000.0, 4000.0, 10000.0];

/// Upper bound on ramp columns.
///
/// A 10-bit framebuffer holds 1024 distinct code values, so more columns than
/// that cannot show anything further — the visible steps at that point *are*
/// the quantisation of the format, which is exactly what the ramp is for.
const RAMP_STEPS_MAX: usize = 1024;

/// Columns for a ramp `w` pixels wide: one per pixel, capped at the 10-bit
/// limit. A fixed low count produces bands far coarser than the format's, which
/// reads as a pipeline fault when it is really just the test pattern.
fn ramp_steps(w: i32) -> usize {
    (w.max(1) as usize).min(RAMP_STEPS_MAX)
}

/// Which pattern is currently displayed.
///
/// Kept in a global so the keybinding can flip it without threading state
/// through every backend — this is a debugging aid, not production plumbing.
static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// Whether the outputs should currently be driven in HDR.
///
/// Toggling this at runtime is the most direct test there is: the same pattern,
/// the same pixels, with only the output's colour space changing. If HDR is
/// actually engaged the difference is unmistakable; if it is not, the two look
/// identical.
const HDR_AUTO: u8 = 0;
const HDR_SDR: u8 = 1;
const HDR_HDR: u8 = 2;
static HDR_OVERRIDE: AtomicU8 = AtomicU8::new(HDR_AUTO);

/// Explicit HDR policy from `ANVIL_HDR`, or `None` to use each connector's
/// EDID capability independently.
pub fn hdr_env_override() -> Option<bool> {
    match std::env::var("ANVIL_HDR").ok().as_deref() {
        Some("0") => Some(false),
        Some(_) => Some(true),
        None => None,
    }
}

/// Flip HDR on the outputs. Returns the new state.
pub fn toggle_hdr() -> bool {
    let current = HDR_OVERRIDE.load(Ordering::SeqCst);
    let next = if current == HDR_SDR { HDR_HDR } else { HDR_SDR };
    HDR_OVERRIDE.store(next, Ordering::SeqCst);
    next == HDR_HDR
}

/// Force the outputs into HDR or SDR, as the Super+H toggle does. Used by the
/// hardware test suite's control channel.
pub fn set_hdr(on: bool) {
    HDR_OVERRIDE.store(if on { HDR_HDR } else { HDR_SDR }, Ordering::SeqCst);
}

/// Runtime override for the outputs, if the environment or key binding set
/// one. `None` leaves every output in its independently detected initial mode.
pub fn hdr_enabled() -> Option<bool> {
    match HDR_OVERRIDE.load(Ordering::SeqCst) {
        HDR_SDR => Some(false),
        HDR_HDR => Some(true),
        _ => None,
    }
}

/// The available test patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pattern {
    /// Perceptual ramp over the full PQ range. Should be smooth top to bottom
    /// with no banding and no early clip.
    PqRamp,
    /// Patches at known absolute luminances, low to high.
    Staircase,
    /// Per-channel ramps — red, green, blue, white stacked. Reveals per-channel
    /// clipping and colour casts in the output path.
    ColorRamps,
    /// Large flat patches at 203 and 1000 cd/m² side by side. The easiest way
    /// to see whether highlights actually exceed diffuse white.
    Highlights,
    /// Pairs of patches: the top half is an sRGB value converted by the
    /// pipeline, the bottom half the CPU-computed expected result written
    /// verbatim. On a correct pipeline each column looks like one solid patch;
    /// a visible seam means the GPU and CPU conversions disagree.
    ConversionCheck,
    /// Distinct corner markers (red top-left, green top-right, blue
    /// bottom-left, white bottom-right) for eyeballing output transforms.
    Orientation,
    /// Nothing — leaves the normal desktop visible.
    Off,
}

impl Pattern {
    // `Off` is first so the default state draws nothing: the overlay is always
    // available, and Super+P cycles into it. Gating creation behind an env var
    // meant the key silently did nothing, which is worse than a no-op.
    const ALL: &'static [Pattern] = &[
        Pattern::Off,
        Pattern::PqRamp,
        Pattern::Staircase,
        Pattern::ColorRamps,
        Pattern::Highlights,
        Pattern::ConversionCheck,
        Pattern::Orientation,
    ];

    /// Human-readable name, used in the log line on switch.
    pub fn name(self) -> &'static str {
        match self {
            Pattern::PqRamp => "PQ ramp (0 -> 10000 cd/m², should be smooth)",
            Pattern::Staircase => "luminance staircase (1 .. 10000 cd/m²)",
            Pattern::ColorRamps => "per-channel ramps (R/G/B/W)",
            Pattern::Highlights => "flat highlights (203 vs 1000 cd/m²)",
            Pattern::ConversionCheck => "conversion check (GPU top vs CPU bottom, columns must match)",
            Pattern::Orientation => "orientation markers (R=TL, G=TR, B=BL, W=BR)",
            Pattern::Off => "off",
        }
    }

    /// Stable machine-readable key, used by the test suite's control channel.
    pub fn key(self) -> &'static str {
        match self {
            Pattern::PqRamp => "pq-ramp",
            Pattern::Staircase => "staircase",
            Pattern::ColorRamps => "color-ramps",
            Pattern::Highlights => "highlights",
            Pattern::ConversionCheck => "conversion-check",
            Pattern::Orientation => "orientation",
            Pattern::Off => "off",
        }
    }

    /// Parse a [`Pattern::key`].
    pub fn from_key(key: &str) -> Option<Pattern> {
        Pattern::ALL.iter().copied().find(|p| p.key() == key)
    }
}

/// Select a pattern by its [`Pattern::key`]. Returns `false` for unknown keys.
pub fn set_pattern(key: &str) -> bool {
    let Some(pattern) = Pattern::from_key(key) else {
        return false;
    };
    let index = Pattern::ALL.iter().position(|p| *p == pattern).unwrap();
    CURRENT.store(index, Ordering::SeqCst);
    true
}

/// The sRGB probe colors exercised by [`Pattern::ConversionCheck`] and the
/// automated verification, chosen to cover the transfer curve's linear toe,
/// the power segment, saturated primaries, and both endpoints.
pub const CHECK_COLORS: &[(&str, [f32; 4])] = &[
    ("white", [1.0, 1.0, 1.0, 1.0]),
    ("gray50", [0.5, 0.5, 0.5, 1.0]),
    ("gray25", [0.25, 0.25, 0.25, 1.0]),
    ("red", [1.0, 0.0, 0.0, 1.0]),
    ("green", [0.0, 1.0, 0.0, 1.0]),
    ("blue", [0.0, 0.0, 1.0, 1.0]),
    ("teal", [0.0, 0.5, 0.5, 1.0]),
    ("black", [0.0, 0.0, 0.0, 1.0]),
];

/// The corner-marker colors used by [`Pattern::Orientation`] and the
/// automated transform verification: (logical corner, sRGB color).
/// Chosen maximally distinct so a sampling error cannot alias two corners.
pub const ORIENTATION_CORNERS: &[(&str, [f32; 4])] = &[
    ("top-left", [1.0, 0.0, 0.0, 1.0]),
    ("top-right", [0.0, 1.0, 0.0, 1.0]),
    ("bottom-left", [0.0, 0.0, 1.0, 1.0]),
    ("bottom-right", [1.0, 1.0, 1.0, 1.0]),
];

/// PQ signal value for an absolute luminance.
fn pq_code_for_nits(nits: f32) -> f32 {
    TransferFunction::St2084Pq.from_linear((nits / 10_000.0).clamp(0.0, 1.0))
}

/// Set the starting pattern from the environment and log the key bindings.
///
/// `ANVIL_HDR_PATTERN=1` starts on the PQ ramp; otherwise the overlay starts
/// `Off` and Super+P brings it up. Call once at startup.
pub fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("ANVIL_HDR_PATTERN").is_some() {
            CURRENT.store(
                Pattern::ALL.iter().position(|p| *p == Pattern::PqRamp).unwrap_or(0),
                Ordering::SeqCst,
            );
        }
        let override_value = match hdr_env_override() {
            Some(false) => HDR_SDR,
            Some(true) => HDR_HDR,
            None => HDR_AUTO,
        };
        HDR_OVERRIDE.store(override_value, Ordering::SeqCst);
        tracing::info!("HDR test patterns — Super+P cycles, Super+Shift+P goes back");
        tracing::info!("Super+H toggles the output between HDR and SDR for A/B comparison");
        for p in Pattern::ALL {
            tracing::info!("    {}", p.name());
        }
        tracing::info!("quit anvil with Ctrl+Alt+Backspace or Super+Q");
    });
}

/// Advance to the next pattern (or the previous one, with `back`).
///
/// Returns the newly selected pattern.
pub fn cycle(back: bool) -> Pattern {
    let n = Pattern::ALL.len();
    let next = CURRENT
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
            Some(if back { (cur + n - 1) % n } else { (cur + 1) % n })
        })
        .map(|prev| if back { (prev + n - 1) % n } else { (prev + 1) % n })
        .unwrap_or(0);
    Pattern::ALL[next]
}

/// The pattern currently selected.
pub fn current() -> Pattern {
    Pattern::ALL[CURRENT.load(Ordering::SeqCst) % Pattern::ALL.len()]
}

/// How a patch's color values are encoded, deciding whether the renderer
/// converts them on the way to the framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchEncoding {
    /// Already encoded for the output (PQ codes, CPU-converted references):
    /// carries the output's own image description, so the pipeline writes the
    /// values verbatim.
    Output,
    /// sRGB values the pipeline is expected to convert into the output space.
    Srgb,
}

/// Holds the solid-colour buffers so they keep a stable identity across frames.
///
/// The damage tracker keys off the buffer, so rebuilding every frame would mark
/// the whole screen damaged forever.
#[derive(Debug, Default)]
pub struct HdrPattern {
    buffers: Vec<(SolidColorBuffer, Point<i32, Logical>, PatchEncoding)>,
    built_for: Option<(Size<i32, Logical>, Pattern, ImageDescription)>,
}

impl HdrPattern {
    fn push(&mut self, x: i32, y: i32, w: i32, h: i32, code: Color32F) {
        self.push_encoded(x, y, w, h, code, PatchEncoding::Output);
    }

    fn push_encoded(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color32F, encoding: PatchEncoding) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.buffers.push((
            SolidColorBuffer::new(Size::<i32, Logical>::from((w, h)), color),
            Point::from((x, y)),
            encoding,
        ));
    }

    /// A horizontal ramp of `steps` columns, `f` mapping 0..1 to a colour.
    fn ramp(&mut self, y: i32, w: i32, h: i32, steps: usize, f: impl Fn(f32) -> Color32F) {
        let step_w = (w as f32 / steps as f32).ceil() as i32;
        for i in 0..steps {
            let t = i as f32 / (steps - 1).max(1) as f32;
            let x = (i as f32 * w as f32 / steps as f32) as i32;
            self.push(x, y, step_w, h, f(t));
        }
    }

    fn rebuild(&mut self, size: Size<i32, Logical>, pattern: Pattern, output_description: ImageDescription) {
        self.buffers.clear();
        self.built_for = Some((size, pattern, output_description));

        let w = size.w.max(1);
        let h = size.h.max(1);
        let grey = |c: f32| Color32F::new(c, c, c, 1.0);

        match pattern {
            Pattern::Off => {}

            Pattern::PqRamp => {
                // Full-height ramp, plus a 100 cd/m² reference strip along the
                // bottom to judge the rest against.
                let ramp_h = h - h / 8;
                self.ramp(0, w, ramp_h, ramp_steps(w), grey);
                let code = pq_code_for_nits(100.0);
                self.push(0, ramp_h, w, h - ramp_h, grey(code));
            }

            Pattern::Staircase => {
                let n = STAIRCASE_NITS.len() as i32;
                let patch_w = (w / n).max(1);
                for (i, nits) in STAIRCASE_NITS.iter().enumerate() {
                    let code = pq_code_for_nits(*nits);
                    self.push(i as i32 * patch_w, 0, patch_w, h, grey(code));
                }
            }

            Pattern::ColorRamps => {
                let band = (h / 4).max(1);
                let chans: [fn(f32) -> Color32F; 4] = [
                    |t| Color32F::new(t, 0.0, 0.0, 1.0),
                    |t| Color32F::new(0.0, t, 0.0, 1.0),
                    |t| Color32F::new(0.0, 0.0, t, 1.0),
                    |t| Color32F::new(t, t, t, 1.0),
                ];
                for (i, f) in chans.into_iter().enumerate() {
                    self.ramp(i as i32 * band, w, band, ramp_steps(w), f);
                }
            }

            Pattern::Highlights => {
                // Two big flats: diffuse white next to a genuine highlight.
                // On a working HDR chain the right half is obviously brighter;
                // on an SDR sink they look nearly identical.
                let half = w / 2;
                self.push(0, 0, half, h, grey(pq_code_for_nits(203.0)));
                self.push(half, 0, w - half, h, grey(pq_code_for_nits(1000.0)));
            }

            Pattern::ConversionCheck => {
                // One column per probe color: the top half rides the pipeline
                // (sRGB in, converted by the renderer), the bottom half is the
                // CPU-computed expected result written verbatim. A correct
                // pipeline shows solid columns without a horizontal seam.
                let n = CHECK_COLORS.len() as i32;
                let patch_w = (w / n).max(1);
                let half = h / 2;
                for (i, (_, srgb)) in CHECK_COLORS.iter().enumerate() {
                    let x = i as i32 * patch_w;
                    let color = Color32F::from(*srgb);
                    let expected =
                        color.convert_color_space(ImageDescription::SRGB, output_description);
                    self.push_encoded(x, 0, patch_w, half, color, PatchEncoding::Srgb);
                    self.push_encoded(x, half, patch_w, h - half, expected, PatchEncoding::Output);
                }
            }

            Pattern::Orientation => {
                // Corner markers sized 1/8th of the output, converted from
                // sRGB like any regular client content.
                let mw = (w / 8).max(1);
                let mh = (h / 8).max(1);
                for (corner, srgb) in ORIENTATION_CORNERS {
                    let (x, y) = match *corner {
                        "top-left" => (0, 0),
                        "top-right" => (w - mw, 0),
                        "bottom-left" => (0, h - mh),
                        _ => (w - mw, h - mh),
                    };
                    self.push_encoded(x, y, mw, mh, Color32F::from(*srgb), PatchEncoding::Srgb);
                }
            }
        }
    }

    /// Render elements for this output, in front-to-back order.
    ///
    /// `output_description` is the image description the output is currently
    /// driven with; raw patches (PQ codes, CPU references) carry it so the
    /// renderer writes them unconverted, while sRGB patches are converted like
    /// any client content.
    pub fn elements(
        &mut self,
        size: Size<i32, Logical>,
        scale: f64,
        output_description: ImageDescription,
    ) -> Vec<SolidColorRenderElement> {
        let pattern = current();
        if self.built_for != Some((size, pattern, output_description)) {
            self.rebuild(size, pattern, output_description);
        }

        self.buffers
            .iter()
            .map(|(buffer, loc, encoding)| {
                let description = match encoding {
                    PatchEncoding::Output => output_description,
                    PatchEncoding::Srgb => ImageDescription::SRGB,
                };
                SolidColorRenderElement::from_buffer_with_description(
                    buffer,
                    loc.to_physical_precise_round(scale),
                    scale,
                    1.0,
                    Kind::Unspecified,
                    description,
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_code_matches_known_anchors() {
        // PQ is defined so that 10000 cd/m² is full scale and 0 is zero.
        assert!((pq_code_for_nits(10_000.0) - 1.0).abs() < 1e-4);
        assert!(pq_code_for_nits(0.0).abs() < 1e-4);
        // 100 cd/m² sits around 0.51 on the PQ curve — the well-known
        // "SDR white is about half of the PQ range" property.
        let c = pq_code_for_nits(100.0);
        assert!((0.50..0.53).contains(&c), "100 nits -> {c}");
    }

    #[test]
    fn brighter_is_always_a_higher_code() {
        let mut last = -1.0f32;
        for nits in STAIRCASE_NITS {
            let c = pq_code_for_nits(*nits);
            assert!(c > last, "{nits} cd/m² -> {c} not greater than {last}");
            last = c;
        }
    }

    #[test]
    fn cycling_wraps_through_every_pattern() {
        let start = current();
        let mut seen = vec![start];
        for _ in 1..Pattern::ALL.len() {
            seen.push(cycle(false));
        }
        assert_eq!(cycle(false), start, "cycling should return to the start");
        for p in Pattern::ALL {
            assert!(seen.contains(p), "{p:?} never appeared while cycling");
        }
    }
}

#[cfg(test)]
mod conversion_tests {
    use super::*;

    #[test]
    fn pattern_keys_round_trip() {
        for pattern in Pattern::ALL {
            assert_eq!(Pattern::from_key(pattern.key()), Some(*pattern));
        }
        assert_eq!(Pattern::from_key("bogus"), None);
    }

    #[test]
    fn conversion_check_pairs_are_consistent() {
        // Every column of the conversion-check pattern pairs an sRGB patch
        // with the CPU-converted value the pipeline is expected to produce.
        let hdr10 = ImageDescription::HDR10;
        let mut pattern = HdrPattern::default();
        pattern.rebuild((800, 600).into(), Pattern::ConversionCheck, hdr10);

        let srgb: Vec<_> = pattern
            .buffers
            .iter()
            .filter(|(_, _, e)| *e == PatchEncoding::Srgb)
            .collect();
        let raw: Vec<_> = pattern
            .buffers
            .iter()
            .filter(|(_, _, e)| *e == PatchEncoding::Output)
            .collect();
        assert_eq!(srgb.len(), CHECK_COLORS.len());
        assert_eq!(raw.len(), CHECK_COLORS.len());

        for ((converted, _, _), (reference, _, _)) in srgb.iter().zip(raw.iter()) {
            let expected = converted
                .color()
                .convert_color_space(ImageDescription::SRGB, hdr10);
            let got = reference.color();
            for (a, b) in expected.components().iter().zip(got.components().iter()) {
                assert!((a - b).abs() < 1e-6, "expected {expected:?}, got {got:?}");
            }
        }
    }

    #[test]
    fn orientation_pattern_covers_all_corners() {
        let mut pattern = HdrPattern::default();
        pattern.rebuild((800, 600).into(), Pattern::Orientation, ImageDescription::SRGB);
        assert_eq!(pattern.buffers.len(), ORIENTATION_CORNERS.len());

        let locations: Vec<_> = pattern.buffers.iter().map(|(_, loc, _)| *loc).collect();
        assert!(locations.contains(&Point::from((0, 0))));
        assert!(locations.iter().any(|l| l.x > 0 && l.y == 0));
        assert!(locations.iter().any(|l| l.x == 0 && l.y > 0));
        assert!(locations.iter().any(|l| l.x > 0 && l.y > 0));
    }
}
