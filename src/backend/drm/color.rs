//! DRM/KMS color property builders
//!
//! This module wraps the kernel UAPI for the HDR and wide-gamut related KMS
//! properties so compositors can drive HDR output without hand-rolling the
//! byte layout. Nothing in this module commits anything to a DRM device on
//! its own — it only builds values that the caller then attaches to a
//! [`drm::control::atomic::AtomicModeReq`] or sets via a
//! [`drm::control::Device`] blob API.
//!
//! Relevant kernel versions:
//!
//! - `HDR_OUTPUT_METADATA` (connector): Linux 5.14+ on AMD, 5.15+ on Intel Gen11+.
//!   The property carries a blob of [`HdrOutputMetadata`] (kernel `struct
//!   hdr_output_metadata`, metadata_type 0 = HDMI Static Metadata Type 1).
//! - `Colorspace` (connector): Linux 4.20+, extended with BT.2020 values in 5.7+.
//!   The property is a string-enum; use [`DrmColorspace::name`] to produce the
//!   matching value at probe time.
//! - `max bpc` (connector): Linux 4.20+. An unsigned range whose `max` reports
//!   the connector's capability; compositors select an actual value in
//!   `[min, max]` via [`recommended_max_bpc`].
//! - `COLOR_ENCODING` + `COLOR_RANGE` (plane): Linux 5.1+. String-enum
//!   properties; use the helpers on [`crate::utils::color::ColorEncoding`] and
//!   [`crate::utils::color::ColorRange`] to pick the value to set.
//!
//! End-to-end commit-side wiring (threading an [`ImageDescription`] from
//! `DrmCompositor` down into the atomic request) is a follow-up. Downstream
//! compositors can in the meantime call [`HdrOutputMetadata::from_image_description`]
//! + [`HdrMetadataBlob::new`] and attach the resulting blob handle to their
//! own [`AtomicModeReq`] using the `HDR_OUTPUT_METADATA` property handle.

use std::io;
use std::sync::Arc;

use drm::control::Device as ControlDevice;

use crate::utils::color::{ColorEncoding, ColorRange, ImageDescription, Primaries, TransferFunction};

use super::DrmDeviceFd;

// ---------------------------------------------------------------------------
// HDR_OUTPUT_METADATA
// ---------------------------------------------------------------------------

/// EOTF values accepted by the kernel `hdr_output_metadata` struct.
///
/// Mirrors `enum hdmi_eotf` from `include/linux/hdmi.h`. The values here are
/// the ones the HDMI 2.0a Static Metadata Type 1 descriptor accepts.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum HdmiEotf {
    /// Traditional gamma, SDR luminance range (e.g. sRGB, BT.1886, Gamma 2.2).
    TraditionalGammaSdr = 0,
    /// Traditional gamma, HDR luminance range (rarely used in practice).
    TraditionalGammaHdr = 1,
    /// SMPTE ST 2084 PQ.
    St2084 = 2,
    /// ARIB STD-B67 HLG / BT.2100-2 HLG.
    Hlg = 3,
}

impl HdmiEotf {
    /// Pick the HDMI EOTF value matching a [`TransferFunction`].
    ///
    /// Unsupported transfer functions (e.g. Log 100, xvYCC) map to the SDR
    /// traditional gamma — the safest fallback.
    pub fn from_transfer_function(tf: TransferFunction) -> Self {
        match tf {
            TransferFunction::St2084Pq => HdmiEotf::St2084,
            TransferFunction::Hlg => HdmiEotf::Hlg,
            _ => HdmiEotf::TraditionalGammaSdr,
        }
    }
}

/// The kernel `struct hdr_output_metadata` (metadata_type 0, HDMI Static
/// Metadata Type 1) as a plain Rust struct.
///
/// The layout matches `include/uapi/drm/drm_mode.h` bit-for-bit:
///
/// ```c
/// struct hdr_metadata_infoframe {
///     u8 eotf;
///     u8 metadata_type;
///     struct { u16 x, y; } display_primaries[3];
///     struct { u16 x, y; } white_point;
///     u16 max_display_mastering_luminance;
///     u16 min_display_mastering_luminance;
///     u16 max_cll;
///     u16 max_fall;
/// };
/// struct hdr_output_metadata {
///     u32 metadata_type;                 // 0 = HDMI Static Metadata Type 1
///     union { struct hdr_metadata_infoframe hdmi_metadata_type1; };
/// };
/// ```
///
/// Primary / white-point chromaticities are stored as `u16` in units of
/// `0.00002` (i.e. `round(x * 50_000)`), exactly as HDMI 2.0a specifies.
/// Luminance values are `u16` cd/m²; `min_display_mastering_luminance` is
/// additionally scaled by `1 / 10000` per HDMI (units of 0.0001 cd/m²).
// NOTE: deliberately `repr(C)` and NOT `packed`. The kernel's
// `struct hdr_output_metadata` is a plain C struct: a `__u32` followed by
// `struct hdr_metadata_infoframe` (alignment 2, size 26), so it is 30 bytes of
// fields padded out to 32 by the u32's 4-byte alignment.
// `drm_property_replace_blob_from_id` size-checks the blob against
// `sizeof(struct hdr_output_metadata)` *exactly*, so a packed 30-byte payload
// is rejected with EINVAL and HDR silently fails to engage.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HdrOutputMetadata {
    /// `0` (Static Metadata Type 1) — the only variant the kernel defines.
    pub metadata_type: u32,
    /// EOTF of the content, per the HDMI 2.0a spec.
    pub eotf: u8,
    /// Kernel inner-struct metadata_type. Currently always `0`.
    pub inner_metadata_type: u8,
    /// Display primaries (red, green, blue) as `u16` * 0.00002.
    pub display_primaries: [ChromaticityU16; 3],
    /// White point as `u16` * 0.00002.
    pub white_point: ChromaticityU16,
    /// Maximum display mastering luminance, cd/m².
    pub max_display_mastering_luminance: u16,
    /// Minimum display mastering luminance, cd/m² * 10000.
    pub min_display_mastering_luminance: u16,
    /// Maximum content light level, cd/m².
    pub max_cll: u16,
    /// Maximum frame-average light level, cd/m².
    pub max_fall: u16,
    /// Explicit tail bytes required by the kernel's 32-byte C layout.
    /// Keeping them as a field makes serializing the complete object safe.
    _padding: [u8; 2],
}

/// CIE 1931 xy chromaticity coordinate in `u16 * 0.00002` units.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChromaticityU16 {
    /// x coordinate * 50_000.
    pub x: u16,
    /// y coordinate * 50_000.
    pub y: u16,
}

impl ChromaticityU16 {
    fn from_float((x, y): (f32, f32)) -> Self {
        Self {
            x: float_to_u16_chroma(x),
            y: float_to_u16_chroma(y),
        }
    }
}

fn float_to_u16_chroma(v: f32) -> u16 {
    // The HDMI 2.0a spec says x and y are 16-bit values scaled by 0.00002,
    // so the valid range is [0, 65535] mapping to [0.0, 1.31068]. Clamp and
    // round for safety.
    (v.max(0.0) * 50_000.0 + 0.5).min(u16::MAX as f32) as u16
}

/// The kernel rejects any `HDR_OUTPUT_METADATA` blob whose length differs from
/// `sizeof(struct hdr_output_metadata)`. Pin it so a layout change cannot
/// silently turn HDR back off.
const _: () = assert!(std::mem::size_of::<HdrOutputMetadata>() == 32);
const _: () = assert!(std::mem::align_of::<HdrOutputMetadata>() == 4);

impl HdrOutputMetadata {
    /// The only metadata_type the kernel currently defines: HDMI Static
    /// Metadata Type 1.
    pub const METADATA_TYPE_STATIC_TYPE_1: u32 = 0;

    /// Build an HDR_OUTPUT_METADATA payload from a renderer
    /// [`ImageDescription`].
    ///
    /// The mastering display primaries (used for the kernel's
    /// `display_primaries` array and `white_point`) are taken from
    /// `desc.mastering_display.primaries` if set, otherwise from
    /// `desc.primaries`. Luminance values come from
    /// `desc.mastering_display.luminance` if set, otherwise from
    /// `desc.luminance`, otherwise zero (which the kernel and downstream
    /// sinks treat as "unknown — display defaults").
    pub fn from_image_description(desc: &ImageDescription) -> Self {
        let primaries = desc
            .mastering_display
            .map(|m| m.primaries)
            .unwrap_or(desc.primaries);
        let luminance = desc.mastering_display.map(|m| m.luminance).or(desc.luminance);

        let display_primaries = [
            ChromaticityU16::from_float(primaries.red),
            ChromaticityU16::from_float(primaries.green),
            ChromaticityU16::from_float(primaries.blue),
        ];
        let white_point = ChromaticityU16::from_float(primaries.white);

        // HDMI's `min_display_mastering_luminance` is cd/m² * 10000 (so a
        // nominal 0.005 cd/m² -> 50). The upper bounds are both cd/m².
        let (max_lum, min_lum_scaled) = match luminance {
            Some(l) => (clamp_u16(l.max), clamp_u16(l.min * 10_000.0)),
            None => (0, 0),
        };

        let mut meta = HdrOutputMetadata::default();
        meta.metadata_type = Self::METADATA_TYPE_STATIC_TYPE_1;
        meta.eotf = HdmiEotf::from_transfer_function(desc.transfer_function) as u8;
        meta.inner_metadata_type = 0;
        meta.display_primaries = display_primaries;
        meta.white_point = white_point;
        meta.max_display_mastering_luminance = max_lum;
        meta.min_display_mastering_luminance = min_lum_scaled;
        meta.max_cll = desc.max_cll.map(clamp_u16).unwrap_or(0);
        meta.max_fall = desc.max_fall.map(clamp_u16).unwrap_or(0);
        meta
    }

    /// Serialize to the exact byte layout the kernel expects.
    ///
    /// The kernel reads this as `struct hdr_output_metadata`; the layout is
    /// `#[repr(C)]`, matching the C struct including its trailing padding.
    pub fn as_bytes(&self) -> &[u8] {
        // Safety: HdrOutputMetadata is #[repr(C)] POD and has an explicit tail
        // field, so every byte in its 32-byte representation is initialized.
        unsafe { std::slice::from_raw_parts((self as *const Self) as *const u8, std::mem::size_of::<Self>()) }
    }
}

#[cfg(test)]
mod abi_tests {
    use super::*;

    /// The kernel compares the blob length against
    /// `sizeof(struct hdr_output_metadata)` exactly. A packed layout is 30
    /// bytes and gets EINVAL, which shows up as HDR silently staying off.
    #[test]
    fn hdr_output_metadata_matches_kernel_layout() {
        assert_eq!(std::mem::size_of::<HdrOutputMetadata>(), 32);
        assert_eq!(std::mem::align_of::<HdrOutputMetadata>(), 4);

        let m = HdrOutputMetadata::default();
        let base = &m as *const _ as usize;
        let off = |p: *const _| p as usize - base;
        assert_eq!(off(&m.metadata_type as *const _ as *const u8), 0);
        assert_eq!(off(&m.eotf as *const _ as *const u8), 4);
        assert_eq!(off(&m.inner_metadata_type as *const _ as *const u8), 5);
        assert_eq!(off(&m.display_primaries as *const _ as *const u8), 6);
        assert_eq!(off(&m.white_point as *const _ as *const u8), 18);
        assert_eq!(off(&m.max_display_mastering_luminance as *const _ as *const u8), 22);
        assert_eq!(off(&m.max_fall as *const _ as *const u8), 28);
        assert_eq!(off(&m._padding as *const _ as *const u8), 30);
        assert_eq!(m.as_bytes().len(), 32);
    }

    /// Padding must be zeroed — the kernel copies all 32 bytes.
    #[test]
    fn trailing_padding_is_zeroed() {
        let meta = HdrOutputMetadata::from_image_description(&ImageDescription::HDR10);
        let bytes = meta.as_bytes();
        assert_eq!(&bytes[30..32], &[0, 0], "trailing padding must be zero");
    }
}

fn clamp_u16(v: f32) -> u16 {
    v.clamp(0.0, u16::MAX as f32).round() as u16
}

// ---------------------------------------------------------------------------
// PropertyBlob wrapper for HDR_OUTPUT_METADATA
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct HdrMetadataBlobInner {
    drm: DrmDeviceFd,
    blob: Option<drm::control::property::Value<'static>>,
}

impl Drop for HdrMetadataBlobInner {
    fn drop(&mut self) {
        if let Some(drm::control::property::Value::Blob(id)) = self.blob.take() {
            // There's nothing we can do if this fails; log at trace level
            // via the ambient tracing subscriber.
            let _ = self.drm.destroy_property_blob(id);
        }
    }
}

/// Owned handle to an `HDR_OUTPUT_METADATA` kernel property blob.
///
/// Mirrors the existing [`crate::backend::drm::PlaneDamageClips`] pattern:
/// the blob is created on the DRM device when the value is constructed, and
/// destroyed when the last [`HdrMetadataBlob`] pointing at it is dropped.
///
/// Hold the handle for as long as the KMS commit referencing it is in
/// flight. Typical use:
///
/// ```no_run
/// # use smithay::backend::drm::color::{HdrMetadataBlob, HdrOutputMetadata};
/// # use smithay::utils::color::ImageDescription;
/// # let drm: smithay::backend::drm::DrmDeviceFd = todo!();
/// let meta = HdrOutputMetadata::from_image_description(&ImageDescription::HDR10);
/// let blob = HdrMetadataBlob::new(&drm, &meta).unwrap();
/// // attach blob.property_value() to an AtomicModeReq and commit…
/// ```
#[derive(Debug, Clone)]
pub struct HdrMetadataBlob {
    inner: Arc<HdrMetadataBlobInner>,
}

impl HdrMetadataBlob {
    /// Create the kernel property blob.
    ///
    /// The blob is destroyed when the last clone of the returned handle is
    /// dropped. Commit to a [`drm::control::atomic::AtomicModeReq`] using the
    /// connector's `HDR_OUTPUT_METADATA` property handle.
    #[profiling::function]
    pub fn new(device: &DrmDeviceFd, metadata: &HdrOutputMetadata) -> io::Result<Self> {
        // `drm::control::Device::create_property_blob` reads `sizeof::<T>()`
        // bytes from the pointer to `T`. Our metadata is `#[repr(C, packed)]`
        // so the layout matches the kernel ABI exactly.
        let blob = device.create_property_blob(metadata)?;
        Ok(Self {
            inner: Arc::new(HdrMetadataBlobInner {
                drm: device.clone(),
                blob: Some(blob),
            }),
        })
    }

    /// The underlying property value suitable for
    /// [`drm::control::atomic::AtomicModeReq::add_property`].
    pub fn property_value(&self) -> drm::control::property::Value<'_> {
        self.inner.blob.unwrap()
    }
}

// ---------------------------------------------------------------------------
// Colorspace property
// ---------------------------------------------------------------------------

/// Named values of the KMS connector `Colorspace` property (string-enum in
/// the kernel).
///
/// These mirror the `DRM_MODE_COLORIMETRY_*` definitions in
/// `include/uapi/drm/drm_mode.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrmColorspace {
    /// `Default` — the connector's out-of-the-box behaviour (typically sRGB).
    Default,
    /// `SMPTE_170M_YCC` — NTSC / SD SMPTE 170M.
    Smpte170MYcc,
    /// `BT709_YCC` — Rec. 709 YCbCr.
    Bt709Ycc,
    /// `XVYCC_601` — xvYCC BT.601.
    Xvycc601,
    /// `XVYCC_709` — xvYCC BT.709.
    Xvycc709,
    /// `SYCC_601` — sYCC BT.601.
    Sycc601,
    /// `opYCC_601` — opYCC BT.601.
    OpYcc601,
    /// `opRGB` — Opponent RGB.
    OpRgb,
    /// `BT2020_CYCC` — BT.2020 constant-luminance YCbCr.
    Bt2020Cycc,
    /// `BT2020_RGB` — BT.2020 RGB (the right answer for HDR10 content).
    Bt2020Rgb,
    /// `BT2020_YCC` — BT.2020 non-constant-luminance YCbCr.
    Bt2020Ycc,
    /// `DCI-P3_RGB_D65` — DCI P3 D65 RGB.
    DciP3RgbD65,
    /// `DCI-P3_RGB_Theater` — DCI P3 theater RGB.
    DciP3RgbTheater,
    /// `RGB_WIDE_FIXED` — wide-gamut fixed-point RGB.
    RgbWideFixed,
    /// `RGB_WIDE_FLOAT` — wide-gamut floating-point RGB.
    RgbWideFloat,
    /// `BT601_YCC` — Rec. 601 YCbCr.
    Bt601Ycc,
}

impl DrmColorspace {
    /// The string identifier used by the kernel's string-enum property.
    ///
    /// Match against `drm::control::property::ValueType::Enum` values when
    /// probing the `Colorspace` connector property.
    pub fn name(self) -> &'static str {
        match self {
            DrmColorspace::Default => "Default",
            DrmColorspace::Smpte170MYcc => "SMPTE_170M_YCC",
            DrmColorspace::Bt709Ycc => "BT709_YCC",
            DrmColorspace::Xvycc601 => "XVYCC_601",
            DrmColorspace::Xvycc709 => "XVYCC_709",
            DrmColorspace::Sycc601 => "SYCC_601",
            DrmColorspace::OpYcc601 => "opYCC_601",
            DrmColorspace::OpRgb => "opRGB",
            DrmColorspace::Bt2020Cycc => "BT2020_CYCC",
            DrmColorspace::Bt2020Rgb => "BT2020_RGB",
            DrmColorspace::Bt2020Ycc => "BT2020_YCC",
            DrmColorspace::DciP3RgbD65 => "DCI-P3_RGB_D65",
            DrmColorspace::DciP3RgbTheater => "DCI-P3_RGB_Theater",
            DrmColorspace::RgbWideFixed => "RGB_WIDE_FIXED",
            DrmColorspace::RgbWideFloat => "RGB_WIDE_FLOAT",
            DrmColorspace::Bt601Ycc => "BT601_YCC",
        }
    }

    /// Parse from the kernel-side string name (returned by
    /// `drm::control::property::Info::values()` for the Colorspace
    /// enumeration property).
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Default" => DrmColorspace::Default,
            "SMPTE_170M_YCC" => DrmColorspace::Smpte170MYcc,
            "BT709_YCC" => DrmColorspace::Bt709Ycc,
            "XVYCC_601" => DrmColorspace::Xvycc601,
            "XVYCC_709" => DrmColorspace::Xvycc709,
            "SYCC_601" => DrmColorspace::Sycc601,
            "opYCC_601" => DrmColorspace::OpYcc601,
            "opRGB" => DrmColorspace::OpRgb,
            "BT2020_CYCC" => DrmColorspace::Bt2020Cycc,
            "BT2020_RGB" => DrmColorspace::Bt2020Rgb,
            "BT2020_YCC" => DrmColorspace::Bt2020Ycc,
            "DCI-P3_RGB_D65" => DrmColorspace::DciP3RgbD65,
            "DCI-P3_RGB_Theater" => DrmColorspace::DciP3RgbTheater,
            "RGB_WIDE_FIXED" => DrmColorspace::RgbWideFixed,
            "RGB_WIDE_FLOAT" => DrmColorspace::RgbWideFloat,
            "BT601_YCC" => DrmColorspace::Bt601Ycc,
            _ => return None,
        })
    }

    /// Select the right connector Colorspace for a given [`ImageDescription`].
    ///
    /// The `Colorspace` property describes the *wire* signal, and Smithay's
    /// DRM compositor always scans out RGB framebuffers — so BT.2020
    /// primaries map to `BT2020_RGB` regardless of the transfer function.
    /// (`BT2020_YCC` would tell the sink to expect YCbCr-encoded data and
    /// mis-decode every pixel.) Display P3 / DCI P3 → the matching P3 value;
    /// everything else → `Default`.
    pub fn from_image_description(desc: &ImageDescription) -> Self {
        if desc.primaries == Primaries::BT2020 {
            DrmColorspace::Bt2020Rgb
        } else if desc.primaries == Primaries::DISPLAY_P3 {
            DrmColorspace::DciP3RgbD65
        } else if desc.primaries == Primaries::DCI_P3 {
            DrmColorspace::DciP3RgbTheater
        } else {
            DrmColorspace::Default
        }
    }
}

// ---------------------------------------------------------------------------
// max bpc
// ---------------------------------------------------------------------------

/// Recommended value for the KMS `max bpc` connector property given a
/// target [`ImageDescription`].
///
/// - HDR content → 10 (required to encode the signal without banding).
/// - Wide-gamut SDR (BT.2020 / P3) → 10 (to preserve gamut headroom).
/// - Plain sRGB → 8.
///
/// Callers should clamp the returned value to the `[min, max]` reported by
/// the kernel for the actual connector.
pub fn recommended_max_bpc(desc: &ImageDescription) -> u8 {
    if desc.is_hdr()
        || desc.primaries == Primaries::BT2020
        || desc.primaries == Primaries::DISPLAY_P3
        || desc.primaries == Primaries::DCI_P3
    {
        10
    } else {
        8
    }
}

// ---------------------------------------------------------------------------
// Plane COLOR_ENCODING / COLOR_RANGE
// ---------------------------------------------------------------------------

/// The string identifier for a plane `COLOR_ENCODING` value, matching the
/// kernel's string-enum `Color Encoding` property.
///
/// Values come from `include/uapi/drm/drm_color_mgmt.h`:
/// `ITU-R BT.601 YCbCr`, `ITU-R BT.709 YCbCr`, `ITU-R BT.2020 YCbCr`.
///
/// RGB buffers don't need this property set (the plane driver infers RGB
/// from the pixel format); this helper returns `None` for
/// [`ColorEncoding::Rgb`].
pub fn plane_color_encoding_name(encoding: ColorEncoding) -> Option<&'static str> {
    Some(match encoding {
        ColorEncoding::Rgb => return None,
        ColorEncoding::Bt601 => "ITU-R BT.601 YCbCr",
        ColorEncoding::Bt709 => "ITU-R BT.709 YCbCr",
        ColorEncoding::Bt2020 => "ITU-R BT.2020 YCbCr",
    })
}

/// The string identifier for a plane `COLOR_RANGE` value.
///
/// Kernel values: `YCbCr limited range`, `YCbCr full range`.
///
/// Only meaningful for YCbCr planes; returns `None` for
/// [`ColorEncoding::Rgb`] so RGB buffers never override the driver's default.
pub fn plane_color_range_name(encoding: ColorEncoding, range: ColorRange) -> Option<&'static str> {
    if encoding == ColorEncoding::Rgb {
        return None;
    }
    Some(match range {
        ColorRange::Full => "YCbCr full range",
        ColorRange::Limited => "YCbCr limited range",
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::color::{Luminance, MasteringDisplay};

    #[test]
    fn hdr_metadata_bytes_have_expected_size() {
        // `struct hdr_output_metadata` in the kernel:
        //   u32 metadata_type                       4
        //   union { struct hdr_metadata_infoframe { // 26
        //     u8 eotf                                1
        //     u8 metadata_type                       1
        //     struct { u16 x, y; } display_primaries[3]  12
        //     struct { u16 x, y; } white_point           4
        //     u16 max_display_mastering_luminance        2
        //     u16 min_display_mastering_luminance        2
        //     u16 max_cll                                2
        //     u16 max_fall                               2
        //   }; };
        // Fields total 4 + 26 = 30 bytes, but the struct is NOT packed in the
        // kernel: the leading __u32 gives it 4-byte alignment, so the compiler
        // pads it out to 32. `drm_property_replace_blob_from_id` compares the
        // blob length against that padded sizeof exactly, so 30 bytes is
        // rejected with EINVAL — which presents as HDR quietly staying off.
        assert_eq!(std::mem::size_of::<HdrOutputMetadata>(), 32);
    }

    // `#[repr(C, packed)]` forbids direct field references in `assert_eq!` —
    // copy-by-value first so the comparison gets an aligned temporary.
    fn field<T: Copy>(x: T) -> T {
        x
    }

    #[test]
    fn hdr_metadata_for_srgb_is_sdr_traditional() {
        let meta = HdrOutputMetadata::from_image_description(&ImageDescription::SRGB);
        assert_eq!(field(meta.eotf), HdmiEotf::TraditionalGammaSdr as u8);
        assert_eq!(field(meta.metadata_type), 0);
        assert_eq!(field(meta.inner_metadata_type), 0);
        // sRGB reference luminance = 80 cd/m² (see Luminance::SRGB).
        assert_eq!(field(meta.max_display_mastering_luminance), 80);
    }

    #[test]
    fn hdr_metadata_for_hdr10_is_pq_and_bt2020() {
        let desc = ImageDescription {
            mastering_display: Some(MasteringDisplay {
                primaries: Primaries::BT2020,
                luminance: Luminance {
                    min: 0.005,
                    max: 1000.0,
                    reference: 203.0,
                },
            }),
            max_cll: Some(1000.0),
            max_fall: Some(400.0),
            ..ImageDescription::HDR10
        };
        let meta = HdrOutputMetadata::from_image_description(&desc);
        assert_eq!(field(meta.eotf), HdmiEotf::St2084 as u8);
        // BT.2020 red x = 0.708 -> 0.708 * 50000 = 35400
        let red = field(meta.display_primaries[0]);
        assert_eq!(field(red.x), 35400);
        assert_eq!(field(red.y), 14600); // 0.292 * 50000
        // D65 white x = 0.3127 -> 15635
        let white = field(meta.white_point);
        assert_eq!(field(white.x), 15635);
        assert_eq!(field(meta.max_display_mastering_luminance), 1000);
        // 0.005 * 10000 = 50.
        assert_eq!(field(meta.min_display_mastering_luminance), 50);
        assert_eq!(field(meta.max_cll), 1000);
        assert_eq!(field(meta.max_fall), 400);
    }

    #[test]
    fn hdr_metadata_bytes_are_packed_and_self_describing() {
        let meta = HdrOutputMetadata::from_image_description(&ImageDescription::HDR10);
        let bytes = meta.as_bytes();
        assert_eq!(bytes.len(), std::mem::size_of::<HdrOutputMetadata>());

        // First 4 bytes: metadata_type = 0 (little-endian u32).
        assert_eq!(&bytes[..4], &[0, 0, 0, 0]);
        // Byte 4: eotf = 2 (ST2084).
        assert_eq!(bytes[4], HdmiEotf::St2084 as u8);
        // Byte 5: inner metadata_type = 0.
        assert_eq!(bytes[5], 0);
    }

    #[test]
    fn colorspace_from_hdr10_is_bt2020_rgb() {
        assert_eq!(
            DrmColorspace::from_image_description(&ImageDescription::HDR10),
            DrmColorspace::Bt2020Rgb,
        );
    }

    #[test]
    fn colorspace_from_bt2020_sdr_is_bt2020_rgb() {
        // The scanout framebuffer is RGB regardless of the transfer function;
        // signalling a YCC colorspace would make the sink mis-decode it.
        let desc = ImageDescription {
            primaries: Primaries::BT2020,
            transfer_function: TransferFunction::Bt1886,
            ..ImageDescription::SRGB
        };
        assert_eq!(
            DrmColorspace::from_image_description(&desc),
            DrmColorspace::Bt2020Rgb
        );
    }

    #[test]
    fn colorspace_from_srgb_is_default() {
        assert_eq!(
            DrmColorspace::from_image_description(&ImageDescription::SRGB),
            DrmColorspace::Default,
        );
    }

    #[test]
    fn colorspace_names_round_trip() {
        for cs in [
            DrmColorspace::Default,
            DrmColorspace::Bt2020Rgb,
            DrmColorspace::Bt2020Ycc,
            DrmColorspace::DciP3RgbD65,
            DrmColorspace::Bt709Ycc,
            DrmColorspace::OpRgb,
        ] {
            assert_eq!(DrmColorspace::from_name(cs.name()), Some(cs));
        }
    }

    #[test]
    fn recommended_max_bpc_classification() {
        assert_eq!(recommended_max_bpc(&ImageDescription::SRGB), 8);
        assert_eq!(recommended_max_bpc(&ImageDescription::HDR10), 10);

        let p3_sdr = ImageDescription {
            primaries: Primaries::DISPLAY_P3,
            ..ImageDescription::SRGB
        };
        assert_eq!(recommended_max_bpc(&p3_sdr), 10);
    }

    #[test]
    fn hdmi_eotf_from_transfer_function() {
        assert_eq!(
            HdmiEotf::from_transfer_function(TransferFunction::Srgb),
            HdmiEotf::TraditionalGammaSdr
        );
        assert_eq!(
            HdmiEotf::from_transfer_function(TransferFunction::St2084Pq),
            HdmiEotf::St2084
        );
        assert_eq!(
            HdmiEotf::from_transfer_function(TransferFunction::Hlg),
            HdmiEotf::Hlg
        );
        assert_eq!(
            HdmiEotf::from_transfer_function(TransferFunction::Gamma22),
            HdmiEotf::TraditionalGammaSdr
        );
    }

    #[test]
    fn plane_color_encoding_names() {
        assert_eq!(plane_color_encoding_name(ColorEncoding::Rgb), None);
        assert_eq!(
            plane_color_encoding_name(ColorEncoding::Bt709),
            Some("ITU-R BT.709 YCbCr")
        );
        assert_eq!(
            plane_color_encoding_name(ColorEncoding::Bt2020),
            Some("ITU-R BT.2020 YCbCr")
        );
    }

    #[test]
    fn plane_color_range_names() {
        assert_eq!(plane_color_range_name(ColorEncoding::Rgb, ColorRange::Full), None);
        assert_eq!(plane_color_range_name(ColorEncoding::Rgb, ColorRange::Limited), None);
        assert_eq!(
            plane_color_range_name(ColorEncoding::Bt709, ColorRange::Full),
            Some("YCbCr full range")
        );
        assert_eq!(
            plane_color_range_name(ColorEncoding::Bt2020, ColorRange::Limited),
            Some("YCbCr limited range")
        );
    }

    #[test]
    fn chromaticity_clamps_overflow() {
        // A clearly-too-big value (x = 1.5) should clamp to u16::MAX rather than overflow.
        let c = ChromaticityU16::from_float((1.5, 0.0));
        assert_eq!(field(c.x), u16::MAX);
        assert_eq!(field(c.y), 0);
    }
}
