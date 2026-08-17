//! GLES color-pipeline helper snippets, matching Rust constants, and the
//! shader-variant key used at runtime dispatch.
//!
//! Three things live here:
//!
//! - The GLSL text of the transfer-function, primary-conversion, and YCbCr
//!   helper snippets, accessible as `&'static str`. The runtime shader
//!   builder prepends these to the implicit texture fragment shader along
//!   with a `#define` preamble that picks the desired code path.
//! - Rust-side matrix constants (`SRGB_TO_BT2020`, `BT2020_TO_SRGB`,
//!   `YCBCR_BT601` / `BT709` / `BT2020`) plus helpers to derive the runtime
//!   primary-conversion matrix Smithay uploads as a uniform for arbitrary
//!   source/destination gamut pairs.
//! - [`ColorVariantKey`], the compile-time key that selects the right shader
//!   variant for a given source-texture / output-frame pair, plus the enums
//!   ([`TfKind`], [`PrimaryConvert`], [`YcbcrKind`]) it is built out of and
//!   mappings from the renderer-facing [`crate::utils::color::ImageDescription`].
//!
//! Unit tests check the hard-coded matrices match the pure
//! [`crate::utils::color::Primaries::conversion_matrix`] math to f32
//! tolerance — so if someone updates the chromaticity tables in
//! `utils::color`, the shader constants have to be updated in lockstep.
//!
//! The runtime dispatch (lazy compile + cache of color-aware shader variants
//! keyed on [`ColorVariantKey`]) is implemented in
//! [`crate::backend::renderer::gles::shaders`] and invoked automatically from
//! `GlesFrame::render_texture_from_to` whenever the derived key is
//! non-identity.

/// GLSL for transfer-function EOTF/OETF helpers.
///
/// Defines `color_eotf_srgb`, `color_oetf_srgb`, `color_eotf_bt1886`,
/// `color_oetf_bt1886`, `color_eotf_gamma22`, `color_oetf_gamma22`,
/// `color_eotf_gamma28`, `color_oetf_gamma28`, `color_eotf_pq`,
/// `color_oetf_pq`, `color_eotf_linear`, `color_oetf_linear`,
/// `color_eotf_hlg`, `color_oetf_hlg`.
pub const TRANSFER_GLSL: &str = include_str!("color/transfer.glsl");

/// GLSL for linear-light RGB primary conversion.
///
/// Declares the `uniform mat3 color_primary_matrix` used by the fragment
/// shader whenever a non-identity primary transform is required.
pub const PRIMARIES_GLSL: &str = include_str!("color/primaries.glsl");

/// GLSL for YCbCr → RGB matrices and range expansion.
///
/// Defines `color_range_expand_limited`, `color_range_expand_full`,
/// `COLOR_YCBCR_BT601`, `COLOR_YCBCR_BT709`, `COLOR_YCBCR_BT2020`.
pub const YCBCR_GLSL: &str = include_str!("color/ycbcr.glsl");

/// ITU-R BT.2390 EETF, applied to the PQ-encoded signal after the destination OETF.
pub const TONEMAP_GLSL: &str = include_str!("color/tonemap.glsl");

/// All color-helper GLSL concatenated (transfer + primaries + YCbCr), in
/// the order they should be prepended to a fragment shader.
pub fn all_color_helpers_glsl() -> String {
    let mut s = String::with_capacity(
        TRANSFER_GLSL.len() + PRIMARIES_GLSL.len() + YCBCR_GLSL.len() + TONEMAP_GLSL.len(),
    );
    s.push_str(TRANSFER_GLSL);
    s.push('\n');
    s.push_str(PRIMARIES_GLSL);
    s.push('\n');
    s.push_str(YCBCR_GLSL);
    s.push_str(TONEMAP_GLSL);
    s
}

/// Linear-light RGB sRGB/BT.709 → BT.2020 primary-conversion matrix, row-major.
pub const SRGB_TO_BT2020: [[f32; 3]; 3] = [
    [0.62740, 0.32928, 0.04332],
    [0.06910, 0.91954, 0.01136],
    [0.01639, 0.08801, 0.89560],
];

/// Linear-light RGB BT.2020 → sRGB/BT.709 primary-conversion matrix, row-major.
pub const BT2020_TO_SRGB: [[f32; 3]; 3] = [
    [1.66050, -0.58764, -0.07286],
    [-0.12455, 1.13290, -0.00835],
    [-0.01815, -0.10057, 1.11872],
];

/// BT.601 YCbCr → RGB matrix, row-major, for full-range input (Y in `[0, 1]`,
/// CbCr in `[-0.5, 0.5]`).
pub const YCBCR_BT601: [[f32; 3]; 3] = [[1.0, 0.0, 1.402], [1.0, -0.344136, -0.714136], [1.0, 1.772, 0.0]];

/// BT.709 YCbCr → RGB matrix.
pub const YCBCR_BT709: [[f32; 3]; 3] = [
    [1.0, 0.0, 1.5748],
    [1.0, -0.187324, -0.468124],
    [1.0, 1.8556, 0.0],
];

/// BT.2020 non-constant-luminance YCbCr → RGB matrix.
pub const YCBCR_BT2020: [[f32; 3]; 3] = [
    [1.0, 0.0, 1.4746],
    [1.0, -0.164553, -0.571353],
    [1.0, 1.8814, 0.0],
];

/// Transfer-function variants the shader pipeline can encode/decode.
///
/// A subset of [`crate::utils::color::TransferFunction`] that has a dedicated
/// GLSL helper in [`TRANSFER_GLSL`]. Arbitrary power curves still need a
/// uniform and are not handled yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TfKind {
    /// Linear (no encoding).
    Linear,
    /// sRGB piece-wise.
    Srgb,
    /// Rec. ITU-R BT.1886 (implemented as gamma 2.4).
    Bt1886,
    /// Pure gamma 2.2.
    Gamma22,
    /// Pure gamma 2.8.
    Gamma28,
    /// SMPTE ST 2084 Perceptual Quantizer.
    Pq,
    /// ARIB STD-B67 HLG.
    Hlg,
}

impl TfKind {
    /// Map a full [`crate::utils::color::TransferFunction`] to the shader kind.
    ///
    /// Returns `None` for transfer functions the GLSL pipeline doesn't
    /// implement yet (e.g. `Power(exp)` with arbitrary exponent).
    pub fn from_transfer_function(tf: crate::utils::color::TransferFunction) -> Option<Self> {
        use crate::utils::color::TransferFunction as T;
        Some(match tf {
            T::Srgb => TfKind::Srgb,
            T::Bt1886 => TfKind::Bt1886,
            T::Gamma22 => TfKind::Gamma22,
            T::Gamma28 => TfKind::Gamma28,
            T::St2084Pq => TfKind::Pq,
            T::Hlg => TfKind::Hlg,
            T::Linear => TfKind::Linear,
            T::Power(_) => return None,
        })
    }

    /// The `#define` name that enables the source-side decode for this TF.
    pub fn src_define(self) -> Option<&'static str> {
        Some(match self {
            TfKind::Linear => return None,
            TfKind::Srgb => "SRC_TF_SRGB",
            TfKind::Bt1886 => "SRC_TF_BT1886",
            TfKind::Gamma22 => "SRC_TF_GAMMA22",
            TfKind::Gamma28 => "SRC_TF_GAMMA28",
            TfKind::Pq => "SRC_TF_PQ",
            TfKind::Hlg => "SRC_TF_HLG",
        })
    }

    /// The `#define` name that enables the destination-side encode for this TF.
    pub fn dst_define(self) -> Option<&'static str> {
        Some(match self {
            TfKind::Linear => return None,
            TfKind::Srgb => "DST_TF_SRGB",
            TfKind::Bt1886 => "DST_TF_BT1886",
            TfKind::Gamma22 => "DST_TF_GAMMA22",
            TfKind::Gamma28 => "DST_TF_GAMMA28",
            TfKind::Pq => "DST_TF_PQ",
            TfKind::Hlg => "DST_TF_HLG",
        })
    }
}

/// Named primary-space conversion variants the shader pipeline supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrimaryConvert {
    /// No conversion (source and destination share primaries).
    Identity,
    /// Legacy alias for the common sRGB → BT.2020 conversion.
    SrgbToBt2020,
    /// Legacy alias for the common BT.2020 → sRGB conversion.
    Bt2020ToSrgb,
    /// Any non-identity primary conversion handled by the runtime matrix.
    Matrix,
}

impl PrimaryConvert {
    /// Pick the right variant for a source/destination primary pair.
    pub fn from_primaries(
        src: &crate::utils::color::Primaries,
        dst: &crate::utils::color::Primaries,
    ) -> Self {
        if src == dst {
            PrimaryConvert::Identity
        } else {
            PrimaryConvert::Matrix
        }
    }

    /// The `#define` name that enables the runtime primary-matrix multiply in
    /// the fragment shader.
    pub fn define(self) -> Option<&'static str> {
        if matches!(self, PrimaryConvert::Identity) {
            None
        } else {
            Some("PRIMARY_MATRIX")
        }
    }

    /// `true` when the shader needs a runtime primary matrix.
    pub fn needs_matrix(self) -> bool {
        !matches!(self, PrimaryConvert::Identity)
    }
}

/// Compute the row-major primary-conversion matrix for a source/destination
/// pair.
pub fn primary_matrix(
    src: &crate::utils::color::Primaries,
    dst: &crate::utils::color::Primaries,
) -> [[f32; 3]; 3] {
    use crate::utils::color::Primaries;

    if src == dst {
        [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
    } else if *src == Primaries::SRGB && *dst == Primaries::BT2020 {
        SRGB_TO_BT2020
    } else if *src == Primaries::BT2020 && *dst == Primaries::SRGB {
        BT2020_TO_SRGB
    } else {
        Primaries::conversion_matrix(src, dst)
    }
}

/// Named YCbCr matrix variants supported by the shader pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum YcbcrKind {
    /// No YCbCr conversion (the texture is RGB already).
    None,
    /// BT.601 (SD).
    Bt601,
    /// BT.709 (HD).
    Bt709,
    /// BT.2020 non-constant-luminance (UHD / HDR10).
    Bt2020,
}

impl YcbcrKind {
    /// Map [`crate::utils::color::ColorEncoding`] to the shader kind.
    pub fn from_color_encoding(encoding: crate::utils::color::ColorEncoding) -> Self {
        use crate::utils::color::ColorEncoding as E;
        match encoding {
            E::Rgb => YcbcrKind::None,
            E::Bt601 => YcbcrKind::Bt601,
            E::Bt709 => YcbcrKind::Bt709,
            E::Bt2020 => YcbcrKind::Bt2020,
        }
    }

    /// The `#define` name that enables this matrix in the fragment shader.
    pub fn define(self) -> Option<&'static str> {
        Some(match self {
            YcbcrKind::None => return None,
            YcbcrKind::Bt601 => "YCBCR_BT601",
            YcbcrKind::Bt709 => "YCBCR_BT709",
            YcbcrKind::Bt2020 => "YCBCR_BT2020",
        })
    }
}

/// Compile-time key that selects which `#define` preamble goes into the
/// texture fragment shader for a given source-texture / output-frame pair.
///
/// The luminance-scale *value* is passed as a per-draw uniform. The key only
/// tracks whether that uniform needs the color-convert shader path to stay
/// active when every other field would otherwise look identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColorVariantKey {
    /// Source transfer characteristic.
    pub src_tf: TfKind,
    /// Destination transfer characteristic.
    pub dst_tf: TfKind,
    /// Primary-space conversion.
    pub primary_convert: PrimaryConvert,
    /// YCbCr matrix (source side).
    pub ycbcr: YcbcrKind,
    /// Source quantization range.
    pub range: crate::utils::color::ColorRange,
    /// Force the color-convert shader path even when transfer / YCbCr / range
    /// are otherwise identity, because the draw still needs luminance scaling.
    pub force_color_convert: bool,
    /// Content is mastered brighter than the destination display, so the BT.2390 roll-off
    /// is compiled in. The luminances themselves ride as a uniform, like the scale does.
    pub tone_map: bool,
}

impl ColorVariantKey {
    /// Key representing "no conversion needed".
    pub const IDENTITY: ColorVariantKey = ColorVariantKey {
        src_tf: TfKind::Srgb,
        dst_tf: TfKind::Srgb,
        primary_convert: PrimaryConvert::Identity,
        ycbcr: YcbcrKind::None,
        range: crate::utils::color::ColorRange::Full,
        force_color_convert: false,
        tone_map: false,
    };

    /// `true` when no color-conversion work is required — the shader pipeline
    /// can short-circuit to the Phase 4a fast path.
    pub fn is_identity(self) -> bool {
        matches!(
            self,
            ColorVariantKey {
                primary_convert: PrimaryConvert::Identity,
                ycbcr: YcbcrKind::None,
                range: crate::utils::color::ColorRange::Full,
                force_color_convert: false,
                tone_map: false,
                src_tf,
                dst_tf,
            } if src_tf == dst_tf
        )
    }

    /// Derive a key from a source texture description, a destination frame
    /// description, and the texture's YCbCr encoding / range.
    ///
    /// Transfer functions not supported by the GLSL pipeline fall back to
    /// [`TfKind::Srgb`] so the draw still goes through (visually incorrect,
    /// but doesn't bail). That case is rare enough in practice — the
    /// color-management protocol Phase 1 only advertises Gamma22 and PQ by
    /// default — that a once-per-key tracing log is emitted on the first
    /// fallback.
    pub fn derive(
        src_description: &crate::utils::color::ImageDescription,
        dst_description: &crate::utils::color::ImageDescription,
        encoding: crate::utils::color::ColorEncoding,
        range: crate::utils::color::ColorRange,
    ) -> Self {
        Self::derive_with_params(src_description, dst_description, encoding, range).0
    }

    /// [`ColorVariantKey::derive`] plus the per-draw uniform values the key was
    /// derived from: the luminance scale and the optional BT.2390 tone-map
    /// parameters. Use this on the draw path so the parameters are computed
    /// exactly once.
    pub fn derive_with_params(
        src_description: &crate::utils::color::ImageDescription,
        dst_description: &crate::utils::color::ImageDescription,
        encoding: crate::utils::color::ColorEncoding,
        range: crate::utils::color::ColorRange,
    ) -> (Self, f32, Option<[f32; 3]>) {
        let src_tf =
            TfKind::from_transfer_function(src_description.transfer_function).unwrap_or(TfKind::Srgb);
        let dst_tf =
            TfKind::from_transfer_function(dst_description.transfer_function).unwrap_or(TfKind::Srgb);
        let primary_convert =
            PrimaryConvert::from_primaries(&src_description.primaries, &dst_description.primaries);
        let ycbcr = YcbcrKind::from_color_encoding(encoding);
        let luminance_scale = Self::luminance_scale(src_description, dst_description);
        let tone_map_params = Self::tone_map_params(src_description, dst_description);

        let key = ColorVariantKey {
            src_tf,
            dst_tf,
            primary_convert,
            ycbcr,
            range,
            tone_map: tone_map_params.is_some(),
            force_color_convert: primary_convert == PrimaryConvert::Identity
                && ycbcr == YcbcrKind::None
                && matches!(range, crate::utils::color::ColorRange::Full)
                && src_tf == dst_tf
                && (luminance_scale - 1.0).abs() > f32::EPSILON,
        };
        (key, luminance_scale, tone_map_params)
    }

    /// Luminance scale between a source and destination description.
    ///
    /// The two families of transfer function do not share a scale: PQ and HLG are absolute
    /// (signal 1.0 means 10000 / 1000 cd/m²) while the SDR curves are relative to reference
    /// white. Converting between them therefore has to go through absolute luminance, not
    /// just a ratio of reference whites.
    ///
    /// Taking sRGB (reference 203 cd/m²) to HDR10 as the example: the old
    /// `src.reference / dst.reference` gave 1.0, which `color_oetf_pq` then encoded as
    /// 10000 cd/m² — white roughly fifty times too bright. Normalising by PQ's own peak
    /// instead yields 203/10000, which encodes back to 203 cd/m² and preserves luminance.
    pub fn luminance_scale(
        src: &crate::utils::color::ImageDescription,
        dst: &crate::utils::color::ImageDescription,
    ) -> f32 {
        // Shared with the CPU path (`Color32F::convert_color_space`) so both
        // agree on descriptions without explicit luminance metadata.
        src.luminance_scale_to(dst)
    }

    /// PQ-encoded `(source peak, display peak, display black)` for the BT.2390 roll-off,
    /// or `None` when the content already fits the display and no curve is needed.
    ///
    /// The source peak is the content's mastering display maximum, falling back to
    /// `max_cll`; the destination is the display's own luminance range.
    pub fn tone_map_params(
        src: &crate::utils::color::ImageDescription,
        dst: &crate::utils::color::ImageDescription,
    ) -> Option<[f32; 3]> {
        use crate::utils::color::TransferFunction;

        // BT.2390 operates in the PQ domain. The shader converts the decoded
        // source back to PQ around the curve before applying destination
        // luminance scaling and its OETF, so PQ content can be mapped to both
        // HDR and SDR destinations.
        if src.transfer_function != TransferFunction::St2084Pq {
            return None;
        }

        let src_peak = src
            .mastering_display
            .map(|m| m.luminance.max)
            .or(src.max_cll)
            .or(src.luminance.map(|l| l.max))
            .filter(|v| *v > 0.0)?;
        let dst_lum = dst.luminance?;
        if dst_lum.max <= 0.0 || src_peak <= dst_lum.max {
            return None;
        }

        let pq = |nits: f32| TransferFunction::St2084Pq.from_linear((nits / 10_000.0).clamp(0.0, 1.0));
        Some([pq(src_peak), pq(dst_lum.max), pq(dst_lum.min)])
    }

    /// The set of `#define` names that should be prepended to the fragment
    /// shader for this key. Empty for an identity key.
    pub fn defines(self) -> Vec<&'static str> {
        if self.is_identity() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(7);
        out.push("COLOR_CONVERT");
        if let Some(d) = self.src_tf.src_define() {
            out.push(d);
        }
        if let Some(d) = self.dst_tf.dst_define() {
            out.push(d);
        }
        if let Some(d) = self.primary_convert.define() {
            out.push(d);
        }
        if let Some(d) = self.ycbcr.define() {
            out.push(d);
        }
        if matches!(self.range, crate::utils::color::ColorRange::Limited) {
            out.push("RANGE_LIMITED");
        }
        if self.tone_map {
            out.push("TONE_MAP");
        }
        out
    }
}

impl Default for ColorVariantKey {
    fn default() -> Self {
        ColorVariantKey::IDENTITY
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::color::{Primaries, TransferFunction};

    fn approx_eq_mat(a: [[f32; 3]; 3], b: [[f32; 3]; 3], eps: f32) -> bool {
        (0..3).all(|i| (0..3).all(|j| (a[i][j] - b[i][j]).abs() < eps))
    }

    #[test]
    fn matrix_constants_match_primary_math() {
        let fwd = Primaries::conversion_matrix(&Primaries::SRGB, &Primaries::BT2020);
        assert!(
            approx_eq_mat(SRGB_TO_BT2020, fwd, 1e-3),
            "hard-coded sRGB→BT2020 {SRGB_TO_BT2020:?} diverges from Primaries::conversion_matrix {fwd:?}"
        );

        let bwd = Primaries::conversion_matrix(&Primaries::BT2020, &Primaries::SRGB);
        assert!(
            approx_eq_mat(BT2020_TO_SRGB, bwd, 1e-3),
            "hard-coded BT2020→sRGB {BT2020_TO_SRGB:?} diverges from Primaries::conversion_matrix {bwd:?}"
        );
    }

    #[test]
    fn ycbcr_matrices_round_trip_white() {
        // Full-range YCbCr (1.0, 0.0, 0.0) = white, should produce RGB (1, 1, 1).
        for mat in [YCBCR_BT601, YCBCR_BT709, YCBCR_BT2020] {
            let r = mat[0][0] * 1.0 + mat[0][1] * 0.0 + mat[0][2] * 0.0;
            let g = mat[1][0] * 1.0 + mat[1][1] * 0.0 + mat[1][2] * 0.0;
            let b = mat[2][0] * 1.0 + mat[2][1] * 0.0 + mat[2][2] * 0.0;
            assert!((r - 1.0).abs() < 1e-4);
            assert!((g - 1.0).abs() < 1e-4);
            assert!((b - 1.0).abs() < 1e-4);
        }
    }

    #[test]
    fn transfer_glsl_contains_expected_functions() {
        for fn_name in [
            "color_eotf_srgb",
            "color_oetf_srgb",
            "color_eotf_bt1886",
            "color_oetf_bt1886",
            "color_eotf_gamma22",
            "color_oetf_gamma22",
            "color_eotf_gamma28",
            "color_oetf_gamma28",
            "color_eotf_pq",
            "color_oetf_pq",
            "color_eotf_hlg",
            "color_oetf_hlg",
        ] {
            assert!(TRANSFER_GLSL.contains(fn_name), "TRANSFER_GLSL missing {fn_name}");
        }
    }

    #[test]
    fn primaries_glsl_contains_runtime_uniform() {
        assert!(
            PRIMARIES_GLSL.contains("uniform mat3 color_primary_matrix;"),
            "PRIMARIES_GLSL missing runtime primary-matrix uniform"
        );
    }

    #[test]
    fn ycbcr_glsl_contains_expected_matrices() {
        for name in [
            "color_range_expand_limited",
            "color_range_expand_full",
            "COLOR_YCBCR_BT601",
            "COLOR_YCBCR_BT709",
            "COLOR_YCBCR_BT2020",
        ] {
            assert!(YCBCR_GLSL.contains(name), "YCBCR_GLSL missing {name}");
        }
    }

    #[test]
    fn all_color_helpers_glsl_is_concatenation() {
        let combined = all_color_helpers_glsl();
        assert!(combined.contains("color_eotf_pq"));
        assert!(combined.contains("uniform mat3 color_primary_matrix"));
        assert!(combined.contains("COLOR_YCBCR_BT2020"));
    }

    #[test]
    fn color_variant_key_identity_has_empty_defines() {
        let key = ColorVariantKey::IDENTITY;
        assert!(key.is_identity());
        assert_eq!(key.defines(), Vec::<&'static str>::new());
    }

    #[test]
    fn color_variant_key_hdr10_to_srgb_defines() {
        let key = ColorVariantKey {
            src_tf: TfKind::Pq,
            dst_tf: TfKind::Srgb,
            primary_convert: PrimaryConvert::Bt2020ToSrgb,
            ycbcr: YcbcrKind::None,
            range: crate::utils::color::ColorRange::Full,
            force_color_convert: false,
            tone_map: false,
        };
        let defines = key.defines();
        assert!(defines.contains(&"COLOR_CONVERT"));
        assert!(defines.contains(&"SRC_TF_PQ"));
        assert!(defines.contains(&"DST_TF_SRGB"));
        assert!(defines.contains(&"PRIMARY_MATRIX"));
        assert!(!defines.contains(&"RANGE_LIMITED"));
    }

    #[test]
    fn color_variant_key_ycbcr_limited_bt709_defines() {
        let key = ColorVariantKey {
            src_tf: TfKind::Srgb,
            dst_tf: TfKind::Srgb,
            primary_convert: PrimaryConvert::Identity,
            ycbcr: YcbcrKind::Bt709,
            range: crate::utils::color::ColorRange::Limited,
            force_color_convert: false,
            tone_map: false,
        };
        let defines = key.defines();
        assert!(defines.contains(&"COLOR_CONVERT"));
        assert!(defines.contains(&"YCBCR_BT709"));
        assert!(defines.contains(&"RANGE_LIMITED"));
        // sRGB → sRGB goes through EOTF/OETF (an algebraic no-op) so the
        // YCbCr RGB values reach linear space for potential blending.
        // Keeping both defines on is simpler and produces correct output.
        assert!(defines.contains(&"SRC_TF_SRGB"));
        assert!(defines.contains(&"DST_TF_SRGB"));
    }

    #[test]
    fn tf_kind_covers_named_transfer_functions() {
        use crate::utils::color::TransferFunction as T;
        assert_eq!(TfKind::from_transfer_function(T::Srgb), Some(TfKind::Srgb));
        assert_eq!(TfKind::from_transfer_function(T::Bt1886), Some(TfKind::Bt1886));
        assert_eq!(TfKind::from_transfer_function(T::Gamma22), Some(TfKind::Gamma22));
        assert_eq!(TfKind::from_transfer_function(T::Gamma28), Some(TfKind::Gamma28));
        assert_eq!(TfKind::from_transfer_function(T::St2084Pq), Some(TfKind::Pq));
        assert_eq!(TfKind::from_transfer_function(T::Hlg), Some(TfKind::Hlg));
        assert_eq!(TfKind::from_transfer_function(T::Linear), Some(TfKind::Linear));
        // Power curve isn't implemented in GLSL yet.
        assert_eq!(TfKind::from_transfer_function(T::Power(2.4)), None);
    }

    #[test]
    fn primary_convert_picks_the_right_matrix() {
        use crate::utils::color::Primaries;
        assert_eq!(
            PrimaryConvert::from_primaries(&Primaries::SRGB, &Primaries::SRGB),
            PrimaryConvert::Identity
        );
        assert_eq!(
            PrimaryConvert::from_primaries(&Primaries::SRGB, &Primaries::BT2020),
            PrimaryConvert::Matrix
        );
        assert_eq!(
            PrimaryConvert::from_primaries(&Primaries::BT2020, &Primaries::SRGB),
            PrimaryConvert::Matrix
        );
        assert_eq!(
            PrimaryConvert::from_primaries(&Primaries::DCI_P3, &Primaries::BT2020),
            PrimaryConvert::Matrix
        );
    }

    #[test]
    fn primary_matrix_handles_non_bt2020_pairs() {
        let matrix = primary_matrix(&Primaries::DCI_P3, &Primaries::BT2020);
        assert!(!approx_eq_mat(
            matrix,
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            1e-4
        ));
    }

    #[test]
    fn color_variant_key_derive_identity_for_srgb_defaults() {
        use crate::utils::color::{ColorEncoding, ColorRange, ImageDescription};
        let key = ColorVariantKey::derive(
            &ImageDescription::SRGB,
            &ImageDescription::SRGB,
            ColorEncoding::Rgb,
            ColorRange::Full,
        );
        assert!(key.is_identity());
    }

    #[test]
    fn color_variant_key_derive_non_identity_for_hdr10_output() {
        use crate::utils::color::{ColorEncoding, ColorRange, ImageDescription};
        let key = ColorVariantKey::derive(
            &ImageDescription::SRGB,
            &ImageDescription::HDR10,
            ColorEncoding::Rgb,
            ColorRange::Full,
        );
        assert!(!key.is_identity());
        assert_eq!(key.src_tf, TfKind::Srgb);
        assert_eq!(key.dst_tf, TfKind::Pq);
        assert_eq!(key.primary_convert, PrimaryConvert::Matrix);
    }

    #[test]
    fn color_variant_key_luminance_only_difference_is_non_identity() {
        use crate::utils::color::{ColorEncoding, ColorRange, ImageDescription, Luminance};

        let src = ImageDescription::SRGB;
        let dst = ImageDescription {
            luminance: Some(Luminance {
                reference: 100.0,
                ..Luminance::SRGB
            }),
            ..ImageDescription::SRGB
        };

        let key = ColorVariantKey::derive(&src, &dst, ColorEncoding::Rgb, ColorRange::Full);
        assert!(!key.is_identity());
        assert!(key.force_color_convert);
        assert_eq!(key.primary_convert, PrimaryConvert::Identity);
        assert_eq!(key.defines(), vec!["COLOR_CONVERT", "SRC_TF_SRGB", "DST_TF_SRGB"]);
    }

    #[test]
    fn luminance_scale_matches_reference_ratio() {
        use crate::utils::color::ImageDescription;
        let scale = ColorVariantKey::luminance_scale(&ImageDescription::SRGB, &ImageDescription::HDR10);
        // PQ is absolute, so the destination normalises by its own 10000 cd/m² peak, not by
        // its reference white. The previous `80/203` here encoded the bug: it drove sRGB
        // white to ~3940 cd/m² instead of leaving it at its own reference.
        let src_ref = ImageDescription::SRGB
            .luminance
            .expect("sRGB has luminance")
            .reference;
        assert!((scale - (src_ref / 10_000.0)).abs() < 1e-6);
        // Identity case returns 1.0.
        let one = ColorVariantKey::luminance_scale(&ImageDescription::SRGB, &ImageDescription::SRGB);
        assert_eq!(one, 1.0);
    }

    #[test]
    fn transfer_functions_cover_named_variants() {
        // Every named TransferFunction used by PR #1143's minimum HDR set
        // must have a matching GLSL helper.
        for tf in [
            TransferFunction::Srgb,
            TransferFunction::Bt1886,
            TransferFunction::Gamma22,
            TransferFunction::Gamma28,
            TransferFunction::St2084Pq,
            TransferFunction::Hlg,
            TransferFunction::Linear,
        ] {
            let fn_stem = match tf {
                TransferFunction::Srgb => "srgb",
                TransferFunction::Bt1886 => "bt1886",
                TransferFunction::Gamma22 => "gamma22",
                TransferFunction::Gamma28 => "gamma28",
                TransferFunction::St2084Pq => "pq",
                TransferFunction::Hlg => "hlg",
                TransferFunction::Linear => "linear",
                _ => unreachable!(),
            };
            assert!(TRANSFER_GLSL.contains(&format!("color_eotf_{fn_stem}")));
            assert!(TRANSFER_GLSL.contains(&format!("color_oetf_{fn_stem}")));
        }
    }

    #[test]
    fn luminance_scale_crosses_absolute_and_relative_domains() {
        use crate::utils::color::ImageDescription;

        let srgb = ImageDescription::SRGB;
        let hdr = ImageDescription::HDR10;

        // Same domain: a plain ratio of reference whites.
        assert!((ColorVariantKey::luminance_scale(&srgb, &srgb) - 1.0).abs() < 1e-6);

        // SDR -> PQ. The signal must land back on the source's own reference white in
        // absolute terms, i.e. scale * 10000 == src reference.
        let scale = ColorVariantKey::luminance_scale(&srgb, &hdr);
        let src_ref = srgb.luminance.expect("sRGB has luminance").reference;
        assert!(
            (scale * 10_000.0 - src_ref).abs() < 1.0,
            "sRGB white should stay at {src_ref} cd/m², got {}",
            scale * 10_000.0
        );
        assert!(scale < 1.0, "must scale down into PQ's absolute range, got {scale}");

        // PQ -> SDR is the inverse.
        let back = ColorVariantKey::luminance_scale(&hdr, &srgb);
        assert!((scale * back - 1.0).abs() < 1e-3, "round trip drifted: {scale} * {back}");
    }

    #[test]
    fn tone_map_engages_only_when_content_exceeds_the_display() {
        use crate::utils::color::{ImageDescription, Luminance, MasteringDisplay};

        let mut dst = ImageDescription::HDR10;
        dst.luminance = Some(Luminance { min: 0.005, max: 1000.0, reference: 203.0 });

        // Content mastered inside the display's range: no curve.
        let mut inside = ImageDescription::HDR10;
        inside.max_cll = Some(600.0);
        assert!(ColorVariantKey::tone_map_params(&inside, &dst).is_none());

        // Content mastered brighter: curve engages, and the parameters are ordered
        // black < display peak < content peak in the PQ domain.
        let mut brighter = ImageDescription::HDR10;
        brighter.max_cll = Some(4000.0);
        let p = ColorVariantKey::tone_map_params(&brighter, &dst).expect("should tone map");
        assert!(p[2] < p[1] && p[1] < p[0], "expected black < display < content, got {p:?}");

        // The mastering display maximum wins over max_cll when both are present.
        let mut mastered = brighter;
        mastered.mastering_display = Some(MasteringDisplay {
            primaries: mastered.primaries,
            luminance: Luminance { min: 0.005, max: 10_000.0, reference: 203.0 },
        });
        let q = ColorVariantKey::tone_map_params(&mastered, &dst).expect("should tone map");
        assert!(q[0] > p[0], "mastering peak should take precedence");

        // SDR still needs the PQ-domain roll-off before its destination OETF.
        let sdr = ColorVariantKey::tone_map_params(&brighter, &ImageDescription::SRGB)
            .expect("PQ highlights should be mapped into the SDR range");
        assert!(sdr[2] < sdr[1] && sdr[1] < sdr[0]);

        assert!(
            ColorVariantKey::tone_map_params(&ImageDescription::HDR10, &ImageDescription::SRGB)
                .is_some(),
            "the source color volume peak must be used when content metadata is absent"
        );

        // Non-PQ sources need a different absolute-light normalization.
        let mut gamma = brighter;
        gamma.transfer_function = TransferFunction::Gamma22;
        assert!(ColorVariantKey::tone_map_params(&gamma, &dst).is_none());
    }
}
