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
    utils::{Logical, Point, Size, color::TransferFunction},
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
    ];

    /// Human-readable name, used in the log line on switch.
    pub fn name(self) -> &'static str {
        match self {
            Pattern::PqRamp => "PQ ramp (0 -> 10000 cd/m², should be smooth)",
            Pattern::Staircase => "luminance staircase (1 .. 10000 cd/m²)",
            Pattern::ColorRamps => "per-channel ramps (R/G/B/W)",
            Pattern::Highlights => "flat highlights (203 vs 1000 cd/m²)",
            Pattern::Off => "off",
        }
    }
}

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

/// Holds the solid-colour buffers so they keep a stable identity across frames.
///
/// The damage tracker keys off the buffer, so rebuilding every frame would mark
/// the whole screen damaged forever.
#[derive(Debug, Default)]
pub struct HdrPattern {
    buffers: Vec<(SolidColorBuffer, Point<i32, Logical>)>,
    built_for: Option<(Size<i32, Logical>, Pattern)>,
}

impl HdrPattern {
    fn push(&mut self, x: i32, y: i32, w: i32, h: i32, code: Color32F) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.buffers.push((
            SolidColorBuffer::new(Size::<i32, Logical>::from((w, h)), code),
            Point::from((x, y)),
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

    fn rebuild(&mut self, size: Size<i32, Logical>, pattern: Pattern) {
        self.buffers.clear();
        self.built_for = Some((size, pattern));

        let w = size.w.max(1);
        let h = size.h.max(1);
        let grey = |c: f32| Color32F::new(c, c, c, 1.0);

        match pattern {
            Pattern::Off => {}

            Pattern::PqRamp => {
                // Full-height ramp, plus a 100 cd/m² reference strip along the
                // bottom to judge the rest against.
                let ramp_h = h - h / 8;
                self.ramp(0, w, ramp_h, ramp_steps(w), |t| grey(t));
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
        }
    }

    /// Render elements for this output, in front-to-back order.
    pub fn elements(&mut self, size: Size<i32, Logical>, scale: f64) -> Vec<SolidColorRenderElement> {
        let pattern = current();
        if self.built_for != Some((size, pattern)) {
            self.rebuild(size, pattern);
        }

        self.buffers
            .iter()
            .map(|(buffer, loc)| {
                SolidColorRenderElement::from_buffer(
                    buffer,
                    loc.to_physical_precise_round(scale),
                    scale,
                    1.0,
                    Kind::Unspecified,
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
