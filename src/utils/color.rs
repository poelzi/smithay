//! Renderer-agnostic color primitives
//!
//! This module contains the types that flow through Smithay's renderer
//! traits to describe the colorimetry of input textures and output frames.
//! Nothing in here touches the GPU directly — the math is in pure Rust,
//! callable at any time, and the shader / DRM plumbing in later phases
//! consumes these types verbatim.
//!
//! The minimum useful mental model is:
//!
//! - An [`ImageDescription`] is a bundle of [`Primaries`] (the color gamut),
//!   a [`TransferFunction`] (the encoding), and optional HDR metadata
//!   ([`Luminance`], [`MasteringDisplay`], `max_cll`, `max_fall`).
//! - A [`ColorTransform`] is an opaque, reference-counted handle describing
//!   "render content with this source description into a frame with that
//!   destination description". Two transforms built from equal descriptions
//!   are pointer-equal via [`ColorTransform::ptr_eq`], so the GLES backend
//!   can cache shader programs keyed on the handle.
//! - [`ColorEncoding`] and [`ColorRange`] mirror the KMS
//!   `COLOR_ENCODING` / `COLOR_RANGE` plane properties and the matrix
//!   coefficients reported by `wp_color_representation_v1`.
//!
//! Phase 1 of the HDR roadmap shipped the `color-management-v1` and
//! `color-representation-v1` protocol state. Phase 2 (this module) makes
//! that metadata reachable from the renderer traits. Phases 3–5 actually
//! honor it in the GLES pipeline and DRM KMS submissions.

use std::sync::Arc;

/// CIE 1931 xy chromaticity coordinates of the three primaries plus the
/// white point.
///
/// Coordinates are linear floats in the `[0.0, 1.0]` range. The protocol
/// layer uses `i32 * 1_000_000`; use [`Primaries::from_scaled`] to convert.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Primaries {
    /// Red primary (x, y)
    pub red: (f32, f32),
    /// Green primary (x, y)
    pub green: (f32, f32),
    /// Blue primary (x, y)
    pub blue: (f32, f32),
    /// White point (x, y)
    pub white: (f32, f32),
}

impl Primaries {
    /// Rec. ITU-R BT.709 / sRGB primaries, D65 white point.
    pub const SRGB: Primaries = Primaries {
        red: (0.640, 0.330),
        green: (0.300, 0.600),
        blue: (0.150, 0.060),
        white: (0.3127, 0.3290),
    };

    /// Alias for [`Primaries::SRGB`] (sRGB and BT.709 share primaries).
    pub const BT709: Primaries = Self::SRGB;

    /// Rec. ITU-R BT.2020 / BT.2100 primaries, D65 white point.
    pub const BT2020: Primaries = Primaries {
        red: (0.708, 0.292),
        green: (0.170, 0.797),
        blue: (0.131, 0.046),
        white: (0.3127, 0.3290),
    };

    /// DCI P3 primaries, DCI white point (approximately 6300 K).
    pub const DCI_P3: Primaries = Primaries {
        red: (0.680, 0.320),
        green: (0.265, 0.690),
        blue: (0.150, 0.060),
        white: (0.314, 0.351),
    };

    /// Display P3 primaries, D65 white point.
    pub const DISPLAY_P3: Primaries = Primaries {
        red: (0.680, 0.320),
        green: (0.265, 0.690),
        blue: (0.150, 0.060),
        white: (0.3127, 0.3290),
    };

    /// Adobe RGB primaries, D65 white point.
    pub const ADOBE_RGB: Primaries = Primaries {
        red: (0.640, 0.330),
        green: (0.210, 0.710),
        blue: (0.150, 0.060),
        white: (0.3127, 0.3290),
    };

    /// Build a [`Primaries`] from protocol-style `i32 * 1_000_000` values.
    pub fn from_scaled(
        r_x: i32,
        r_y: i32,
        g_x: i32,
        g_y: i32,
        b_x: i32,
        b_y: i32,
        w_x: i32,
        w_y: i32,
    ) -> Primaries {
        const SCALE: f32 = 1e-6;
        Primaries {
            red: (r_x as f32 * SCALE, r_y as f32 * SCALE),
            green: (g_x as f32 * SCALE, g_y as f32 * SCALE),
            blue: (b_x as f32 * SCALE, b_y as f32 * SCALE),
            white: (w_x as f32 * SCALE, w_y as f32 * SCALE),
        }
    }

    /// 3×3 matrix that converts linear-light RGB in this color space to CIE XYZ.
    ///
    /// Uses the standard construction from SMPTE RP 177: starting from the
    /// primary chromaticities `(x, y)` and `z = 1 - x - y`, solve for per-channel
    /// scale factors so that `M * [1, 1, 1]^T` equals the XYZ of the white point.
    pub fn rgb_to_xyz(&self) -> [[f32; 3]; 3] {
        let r = xyz_from_xy(self.red);
        let g = xyz_from_xy(self.green);
        let b = xyz_from_xy(self.blue);
        let w = xyz_from_xy(self.white);
        let w_xyz = [w[0] / self.white.1, 1.0, w[2] / self.white.1];

        // Primaries as columns
        let primaries = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
        let inv = invert_3x3(primaries);
        let scale = mat3_vec(inv, w_xyz);

        [
            [r[0] * scale[0], g[0] * scale[1], b[0] * scale[2]],
            [r[1] * scale[0], g[1] * scale[1], b[1] * scale[2]],
            [r[2] * scale[0], g[2] * scale[1], b[2] * scale[2]],
        ]
    }

    /// 3×3 matrix that converts linear-light RGB in `from` primaries to
    /// linear-light RGB in `to` primaries.
    ///
    /// The white points of both spaces are assumed to be equal; a proper
    /// chromatic-adaptation transform (Bradford, CAT02) is left for a
    /// follow-up — in the current HDR roadmap the only pair we actually
    /// convert across is sRGB ⇄ BT.2020, both of which use D65.
    pub fn conversion_matrix(from: &Primaries, to: &Primaries) -> [[f32; 3]; 3] {
        let m_from = from.rgb_to_xyz();
        let m_to_inv = invert_3x3(to.rgb_to_xyz());
        mat3_mul(m_to_inv, m_from)
    }
}

fn xyz_from_xy((x, y): (f32, f32)) -> [f32; 3] {
    [x, y, 1.0 - x - y]
}

fn invert_3x3(m: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    // Standard adjugate / determinant formula. Primaries matrices have
    // determinants well away from zero, so no pivoting is needed.
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    let inv_det = 1.0 / det;
    [
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv_det,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv_det,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv_det,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv_det,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv_det,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv_det,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv_det,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv_det,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv_det,
        ],
    ]
}

fn mat3_vec(m: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

fn mat3_mul(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}

/// Color channel transfer characteristic (a.k.a. EOTF/OETF).
///
/// Variants deliberately track the H.273 / color-management-v1 enumeration
/// so there is a 1:1 mapping with the wire protocol, but the math methods
/// here ([`TransferFunction::to_linear`], [`TransferFunction::from_linear`])
/// are pure Rust and useful for CPU-side correctness tests of shader output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TransferFunction {
    /// Rec. ITU-R BT.1886 (default display TF for SDR broadcast content).
    Bt1886,
    /// Pure power 2.2 curve.
    Gamma22,
    /// Pure power 2.8 curve.
    Gamma28,
    /// sRGB piece-wise curve (IEC 61966-2-1).
    Srgb,
    /// Linear (optical = electrical).
    Linear,
    /// SMPTE ST 2084 Perceptual Quantizer (PQ).
    St2084Pq,
    /// ARIB STD-B67 Hybrid Log-Gamma.
    Hlg,
    /// Power curve with an arbitrary exponent (e.g. `eexp / 10_000` from the
    /// protocol's `set_tf_power`).
    Power(f32),
}

impl TransferFunction {
    /// Decode a normalized `encoded` signal value to a normalized linear
    /// light value.
    ///
    /// For the SDR curves the range is `[0.0, 1.0]`; for PQ the linear
    /// output is `cd/m² / 10000` (so `1.0` = 10000 cd/m²).
    pub fn to_linear(self, encoded: f32) -> f32 {
        match self {
            TransferFunction::Linear => encoded,
            TransferFunction::Gamma22 => encoded.max(0.0).powf(2.2),
            TransferFunction::Gamma28 => encoded.max(0.0).powf(2.8),
            TransferFunction::Srgb => {
                if encoded <= 0.040_45 {
                    encoded / 12.92
                } else {
                    ((encoded + 0.055) / 1.055).powf(2.4)
                }
            }
            TransferFunction::Bt1886 => encoded.max(0.0).powf(2.4),
            TransferFunction::St2084Pq => pq_to_linear(encoded),
            TransferFunction::Hlg => hlg_to_linear(encoded),
            TransferFunction::Power(exp) => encoded.max(0.0).powf(exp),
        }
    }

    /// Encode a normalized linear light value to a signal value.
    ///
    /// Inverse of [`Self::to_linear`] for finite inputs in the valid domain.
    pub fn from_linear(self, linear: f32) -> f32 {
        match self {
            TransferFunction::Linear => linear,
            TransferFunction::Gamma22 => linear.max(0.0).powf(1.0 / 2.2),
            TransferFunction::Gamma28 => linear.max(0.0).powf(1.0 / 2.8),
            TransferFunction::Srgb => {
                if linear <= 0.003_130_8 {
                    linear * 12.92
                } else {
                    1.055 * linear.max(0.0).powf(1.0 / 2.4) - 0.055
                }
            }
            TransferFunction::Bt1886 => linear.max(0.0).powf(1.0 / 2.4),
            TransferFunction::St2084Pq => linear_to_pq(linear),
            TransferFunction::Hlg => linear_to_hlg(linear),
            TransferFunction::Power(exp) => linear.max(0.0).powf(1.0 / exp),
        }
    }

    /// Whether this transfer function encodes HDR-range signal.
    pub fn is_hdr(self) -> bool {
        matches!(self, TransferFunction::St2084Pq | TransferFunction::Hlg)
    }
}

// ST 2084 PQ constants (SMPTE ST 2084:2014, Table 4 "PQ constants").
const PQ_M1: f32 = 2610.0 / 16384.0; // 0.1593017578125
const PQ_M2: f32 = 2523.0 / 4096.0 * 128.0; // 78.84375
const PQ_C1: f32 = 3424.0 / 4096.0; // 0.8359375
const PQ_C2: f32 = 2413.0 / 4096.0 * 32.0; // 18.8515625
const PQ_C3: f32 = 2392.0 / 4096.0 * 32.0; // 18.6875

fn linear_to_pq(linear: f32) -> f32 {
    let l = linear.clamp(0.0, 1.0);
    let lm1 = l.powf(PQ_M1);
    let num = PQ_C1 + PQ_C2 * lm1;
    let den = 1.0 + PQ_C3 * lm1;
    (num / den).powf(PQ_M2)
}

fn pq_to_linear(encoded: f32) -> f32 {
    let e = encoded.clamp(0.0, 1.0);
    let em2 = e.powf(1.0 / PQ_M2);
    let num = (em2 - PQ_C1).max(0.0);
    let den = PQ_C2 - PQ_C3 * em2;
    (num / den).powf(1.0 / PQ_M1)
}

// HLG constants (ARIB STD-B67 / BT.2100-2 Table 5).
const HLG_A: f32 = 0.178_832_77;
const HLG_B: f32 = 1.0 - 4.0 * HLG_A;
// c = 0.5 - a * ln(4a). Numerical value per BT.2100-2 — spelled out as a
// literal because f32::ln is not const on stable.
const HLG_C: f32 = 0.559_910_73;

fn linear_to_hlg(linear: f32) -> f32 {
    let l = linear.max(0.0);
    if l <= 1.0 / 12.0 {
        (3.0 * l).sqrt()
    } else {
        HLG_A * (12.0 * l - HLG_B).ln() + HLG_C
    }
}

fn hlg_to_linear(encoded: f32) -> f32 {
    let e = encoded.max(0.0);
    if e <= 0.5 {
        (e * e) / 3.0
    } else {
        (((e - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
    }
}

/// Primary color volume luminance range plus a reference-white level
/// (all in cd/m²).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Luminance {
    /// Minimum luminance of the primary color volume.
    pub min: f32,
    /// Maximum luminance of the primary color volume.
    pub max: f32,
    /// Luminance at which the image's nominal white is displayed.
    /// BT.2408 recommends 203 cd/m² for HDR mastering, 80 cd/m² for sRGB.
    pub reference: f32,
}

impl Luminance {
    /// sRGB reference: 0.2 cd/m² min / 80 cd/m² max / 80 cd/m² reference
    /// (from [color.org](https://www.color.org/chardata/rgb/srgb.xalter)).
    pub const SRGB: Luminance = Luminance {
        min: 0.2,
        max: 80.0,
        reference: 80.0,
    };

    /// HDR10: 0.005 / 10000 / 203 cd/m² per BT.2408-7.
    pub const HDR10: Luminance = Luminance {
        min: 0.005,
        max: 10_000.0,
        reference: 203.0,
    };
}

/// Mastering display primaries + luminance range (target color volume).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MasteringDisplay {
    /// Target color volume primaries.
    pub primaries: Primaries,
    /// Target color volume luminance range.
    pub luminance: Luminance,
}

/// Complete description of the colorimetry of an image.
///
/// This is the renderer-facing concrete form. The protocol-facing handle
/// in [`crate::wayland::color_management::ImageDescription`] wraps similar
/// information but behind reference counting + an identity number, and is
/// converted to this type via
/// [`crate::wayland::color_management::ImageDescription::to_render_description`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageDescription {
    /// Primary color volume primaries.
    pub primaries: Primaries,
    /// Transfer characteristic used by the encoded signal.
    pub transfer_function: TransferFunction,
    /// Optional primary color volume luminance + reference white.
    pub luminance: Option<Luminance>,
    /// Optional target color volume (SMPTE ST 2086 mastering display).
    pub mastering_display: Option<MasteringDisplay>,
    /// Optional maximum content light level (cd/m²).
    pub max_cll: Option<f32>,
    /// Optional maximum frame-average light level (cd/m²).
    pub max_fall: Option<f32>,
}

impl ImageDescription {
    /// sRGB image description (BT.709 primaries + sRGB TF + sRGB luminance).
    pub const SRGB: ImageDescription = ImageDescription {
        primaries: Primaries::SRGB,
        transfer_function: TransferFunction::Srgb,
        luminance: Some(Luminance::SRGB),
        mastering_display: None,
        max_cll: None,
        max_fall: None,
    };

    /// HDR10 image description (BT.2020 primaries + PQ + HDR10 luminance,
    /// no mastering metadata — add it for actual content).
    pub const HDR10: ImageDescription = ImageDescription {
        primaries: Primaries::BT2020,
        transfer_function: TransferFunction::St2084Pq,
        luminance: Some(Luminance::HDR10),
        mastering_display: None,
        max_cll: None,
        max_fall: None,
    };

    /// Whether this description represents HDR content.
    ///
    /// True if the transfer function is HDR or the primary color volume
    /// reference white exceeds ~100 cd/m².
    pub fn is_hdr(&self) -> bool {
        self.transfer_function.is_hdr() || matches!(self.luminance, Some(l) if l.reference > 100.0)
    }

    /// The absolute luminance in cd/m² that an encoded signal value of `1.0`
    /// represents for this description.
    ///
    /// PQ and HLG are absolute transfer functions (10000 / 1000 cd/m² at full
    /// scale); the SDR curves are relative to the reference white, defaulting
    /// to sRGB's 80 cd/m² when no explicit luminance is set. Every luminance
    /// scaling in Smithay (CPU color conversion, the GLES shader uniform, the
    /// direct-scanout gate) derives its factor from this single definition so
    /// the paths cannot diverge.
    pub fn full_scale_nits(&self) -> f32 {
        match self.transfer_function {
            TransferFunction::St2084Pq => 10_000.0,
            TransferFunction::Hlg => 1_000.0,
            _ => self
                .luminance
                .map(|l| l.reference)
                .unwrap_or(Luminance::SRGB.reference),
        }
    }

    /// Multiplier to apply to linear light decoded from `self` before encoding
    /// it for `dst`, so that reference white keeps its absolute luminance.
    ///
    /// `1.0` when both descriptions resolve to the same full-scale luminance.
    pub fn luminance_scale_to(&self, dst: &ImageDescription) -> f32 {
        let src_nits = self.full_scale_nits();
        let dst_nits = dst.full_scale_nits();
        if src_nits > 0.0 && dst_nits > 0.0 {
            src_nits / dst_nits
        } else {
            1.0
        }
    }
}

impl Default for ImageDescription {
    fn default() -> Self {
        Self::SRGB
    }
}

/// YCbCr matrix coefficients, mirroring `wp_color_representation_surface_v1`
/// and the DRM plane `COLOR_ENCODING` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorEncoding {
    /// Identity matrix — the buffer is already RGB.
    Rgb,
    /// BT.601 YCbCr (SD).
    Bt601,
    /// BT.709 YCbCr (HD).
    Bt709,
    /// BT.2020 YCbCr (UHD, including BT.2020 NCL for HDR10).
    Bt2020,
}

impl Default for ColorEncoding {
    fn default() -> Self {
        ColorEncoding::Rgb
    }
}

/// Quantization range, mirroring DRM plane `COLOR_RANGE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Full (`[0, 2^n - 1]`).
    Full,
    /// Limited / studio (e.g. `[16, 235]` for 8-bit BT.709).
    Limited,
}

impl Default for ColorRange {
    fn default() -> Self {
        ColorRange::Full
    }
}

/// Opaque, reference-counted handle describing a
/// `source_image_description → destination_image_description` transform.
///
/// Cheaply cloned. Two `ColorTransform`s are [`ColorTransform::ptr_eq`]
/// exactly when they share the same underlying record, which lets GPU
/// backends cache shader programs by pointer identity instead of by
/// comparing the full descriptions each frame.
#[derive(Debug, Clone)]
pub struct ColorTransform(Arc<ColorTransformInner>);

#[derive(Debug)]
struct ColorTransformInner {
    src: ImageDescription,
    dst: ImageDescription,
    /// Pre-computed 3×3 linear-light RGB→RGB primary-conversion matrix.
    matrix: [[f32; 3]; 3],
    /// [`ImageDescription::luminance_scale_to`] of `src` towards `dst`.
    luminance_scale: f32,
}

impl ColorTransform {
    /// Build a transform from `src` to `dst`.
    ///
    /// If the two descriptions are structurally identical, a pointer-equal
    /// reference to [`ColorTransform::IDENTITY`] is returned — this is the
    /// fast path that GPU backends detect for the "no conversion needed"
    /// case.
    pub fn new(src: ImageDescription, dst: ImageDescription) -> Self {
        if src == dst {
            return Self::identity();
        }
        let matrix = Primaries::conversion_matrix(&src.primaries, &dst.primaries);
        let luminance_scale = src.luminance_scale_to(&dst);
        ColorTransform(Arc::new(ColorTransformInner {
            src,
            dst,
            matrix,
            luminance_scale,
        }))
    }

    /// Identity transform. All compositors share the same singleton — two
    /// calls to [`Self::identity`] are pointer-equal.
    pub fn identity() -> Self {
        IDENTITY.with(|i| i.clone())
    }

    /// The source description.
    pub fn source(&self) -> &ImageDescription {
        &self.0.src
    }

    /// The destination description.
    pub fn destination(&self) -> &ImageDescription {
        &self.0.dst
    }

    /// 3×3 matrix converting linear-light RGB from source primaries to
    /// destination primaries. Equals `conversion_matrix(src, dst)`.
    pub fn primary_matrix(&self) -> [[f32; 3]; 3] {
        self.0.matrix
    }

    /// Multiplier to apply between source decoding and destination encoding
    /// to keep the reference-white level of source content at the
    /// destination's reference-white level.
    ///
    /// Computed through absolute luminance ([`ImageDescription::luminance_scale_to`]),
    /// so PQ / HLG sources and destinations scale correctly. `1.0` when the
    /// descriptions already share a full-scale luminance.
    pub fn luminance_scale(&self) -> f32 {
        self.0.luminance_scale
    }

    /// Whether this transform is structurally the identity (no color
    /// conversion needed). Fast-path check for renderer backends.
    pub fn is_identity(&self) -> bool {
        self.0.src == self.0.dst
    }

    /// Pointer equality against another transform.
    ///
    /// Stable across clones: two `ColorTransform::clone()`s of the same
    /// handle are `ptr_eq`. GPU backends use this to key a shader-program
    /// cache.
    pub fn ptr_eq(&self, other: &ColorTransform) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl PartialEq for ColorTransform {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other) || (self.0.src == other.0.src && self.0.dst == other.0.dst)
    }
}

impl ColorTransform {
    /// sRGB→sRGB identity transform, as a `&'static`-equivalent accessor.
    ///
    /// Kept for callers that want a stable reference, e.g.
    /// `let xf = ColorTransform::IDENTITY.clone();`. Pointer-equal to
    /// [`ColorTransform::identity`] within a thread.
    pub const IDENTITY: IdentityStub = IdentityStub;
}

/// Zero-sized helper so [`ColorTransform::IDENTITY`] can live as a const.
///
/// Calling `.clone()` on it returns a real [`ColorTransform`] identity
/// handle. This dance exists because `Arc` is not const-constructible on
/// stable Rust.
#[derive(Debug)]
pub struct IdentityStub;

impl IdentityStub {
    /// Return the identity transform (pointer-equal to
    /// [`ColorTransform::identity`]).
    #[allow(clippy::should_implement_trait)]
    pub fn clone(&self) -> ColorTransform {
        ColorTransform::identity()
    }
}

thread_local! {
    static IDENTITY: ColorTransform = ColorTransform(Arc::new(ColorTransformInner {
        src: ImageDescription::SRGB,
        dst: ImageDescription::SRGB,
        matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        luminance_scale: 1.0,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() < eps
    }

    fn approx_eq_mat(a: [[f32; 3]; 3], b: [[f32; 3]; 3], eps: f32) -> bool {
        (0..3).all(|i| (0..3).all(|j| approx_eq(a[i][j], b[i][j], eps)))
    }

    #[test]
    fn srgb_to_srgb_is_identity() {
        let m = Primaries::conversion_matrix(&Primaries::SRGB, &Primaries::SRGB);
        let id = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        assert!(approx_eq_mat(m, id, 1e-4), "{m:?} !~ identity");
    }

    #[test]
    fn bt2020_round_trip_is_identity() {
        let fwd = Primaries::conversion_matrix(&Primaries::SRGB, &Primaries::BT2020);
        let bwd = Primaries::conversion_matrix(&Primaries::BT2020, &Primaries::SRGB);
        let round = mat3_mul(bwd, fwd);
        let id = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        assert!(approx_eq_mat(round, id, 1e-3), "{round:?} !~ identity");
    }

    #[test]
    fn srgb_transfer_round_trips_at_sample_points() {
        for v in [0.0, 0.1, 0.5, 0.8, 1.0] {
            let lin = TransferFunction::Srgb.to_linear(v);
            let enc = TransferFunction::Srgb.from_linear(lin);
            assert!(approx_eq(enc, v, 1e-4), "sRGB {v} -> {lin} -> {enc}");
        }
    }

    #[test]
    fn gamma22_transfer_round_trips() {
        for v in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let lin = TransferFunction::Gamma22.to_linear(v);
            let enc = TransferFunction::Gamma22.from_linear(lin);
            assert!(approx_eq(enc, v, 1e-4), "gamma22 {v} -> {lin} -> {enc}");
        }
    }

    #[test]
    fn pq_transfer_round_trips() {
        for v in [0.0, 0.1, 0.58, 1.0] {
            let lin = TransferFunction::St2084Pq.to_linear(v);
            let enc = TransferFunction::St2084Pq.from_linear(lin);
            assert!(approx_eq(enc, v, 1e-3), "PQ {v} -> {lin} -> {enc}");
        }
    }

    #[test]
    fn pq_boundary_luminance_values() {
        // 0 -> 0 cd/m², 1 -> 10000 cd/m² (normalized to [0,1])
        assert!(approx_eq(TransferFunction::St2084Pq.to_linear(0.0), 0.0, 1e-4));
        assert!(approx_eq(TransferFunction::St2084Pq.to_linear(1.0), 1.0, 1e-3));
        assert!(approx_eq(TransferFunction::St2084Pq.from_linear(1.0), 1.0, 1e-3));
    }

    #[test]
    fn hlg_transfer_round_trips() {
        for v in [0.0, 0.1, 0.5, 0.9, 1.0] {
            let lin = TransferFunction::Hlg.to_linear(v);
            let enc = TransferFunction::Hlg.from_linear(lin);
            assert!(approx_eq(enc, v, 1e-3), "HLG {v} -> {lin} -> {enc}");
        }
    }

    #[test]
    fn color_transform_identity_is_ptr_equal() {
        let a = ColorTransform::identity();
        let b = ColorTransform::identity();
        assert!(a.ptr_eq(&b));
        assert!(a.is_identity());
        assert_eq!(a.luminance_scale(), 1.0);
    }

    #[test]
    fn color_transform_equal_descriptions_yield_identity() {
        let t = ColorTransform::new(ImageDescription::SRGB, ImageDescription::SRGB);
        let id = ColorTransform::identity();
        assert!(t.ptr_eq(&id));
    }

    #[test]
    fn color_transform_different_descriptions_are_not_identity() {
        let t = ColorTransform::new(ImageDescription::SRGB, ImageDescription::HDR10);
        assert!(!t.is_identity());
        let id = ColorTransform::identity();
        assert!(!t.ptr_eq(&id));
        // PQ is absolute: signal 1.0 is 10000 cd/m², so sRGB white (80 cd/m²)
        // maps to 80/10000 of full scale. The old reference-ratio 80/203 sent
        // white to ~3940 cd/m².
        let expected = 80.0 / 10_000.0;
        assert!((t.luminance_scale() - expected).abs() < 1e-6);
    }

    #[test]
    fn image_description_is_hdr_truth_table() {
        assert!(!ImageDescription::SRGB.is_hdr());
        assert!(ImageDescription::HDR10.is_hdr());

        let sdr_high_ref = ImageDescription {
            luminance: Some(Luminance {
                min: 0.2,
                max: 200.0,
                reference: 150.0,
            }),
            ..ImageDescription::SRGB
        };
        assert!(sdr_high_ref.is_hdr());

        let hlg = ImageDescription {
            transfer_function: TransferFunction::Hlg,
            ..ImageDescription::HDR10
        };
        assert!(hlg.is_hdr());
    }

    #[test]
    fn primaries_from_scaled_matches_constants() {
        let p = Primaries::from_scaled(
            640_000, 330_000, 300_000, 600_000, 150_000, 60_000, 312_700, 329_000,
        );
        assert!((p.red.0 - 0.640).abs() < 1e-5);
        assert!((p.white.1 - 0.329).abs() < 1e-5);
    }
}
