//! Implementation of the `wp_color_management_v1` Wayland protocol
//!
//! This module exposes the staging `color-management-v1` protocol at
//! interface version 1, letting clients attach [`ImageDescription`]s to their
//! surfaces and query the preferred description of a surface or output.
//!
//! The cached per-surface [`ColorManagementSurfaceCachedState`] is populated on
//! commit and can be read by a renderer. Smithay's GLES renderer now honors
//! that metadata for texture draws, while output-image-description plumbing
//! into the final scanout path (for example DRM HDR metadata and output-frame
//! configuration) remains staged follow-up work; see the HDR roadmap.
//!
//! The following subset is implemented:
//!
//! - Advertised features: `perceptual` rendering intent, `parametric` creator,
//!   `set_mastering_display_primaries`, `extended_target_volume`.
//! - Named transfer functions and primaries as configured by the compositor
//!   via [`ColorManagementState::new`]. The minimum sensible set is
//!   `{TransferFunction::Gamma22, TransferFunction::St2084Pq}` ×
//!   `{Primaries::Srgb, Primaries::Bt2020}`, which matches Drakulix's
//!   minimum-viable scope for fullscreen HDR clients.
//! - `wp_color_management_surface_feedback_v1::preferred_changed` events are
//!   emitted when a compositor calls
//!   [`ColorManagementState::set_preferred_image_description`] with a
//!   description other than the one already advertised.
//! - `wp_color_management_output_v1::image_description_changed` events are
//!   emitted when a compositor calls
//!   [`ColorManagementState::set_output_image_description`] with a description
//!   other than the one already advertised. Neither event is sent when the
//!   client first creates the object - the spec has it call
//!   `get_image_description` / `get_preferred` at that point instead.
//!
//! Not yet implemented in this phase (returns `unsupported_feature`):
//!
//! - ICC creator (`icc_v2_v4` feature).
//! - `create_windows_scrgb` (`windows_scrgb` feature).
//! - Custom primaries via CIE xy (`set_primaries` feature).
//! - Power-curve transfer functions (`set_tf_power` feature).
//! - Explicit luminance ranges (`set_luminances` feature).
//! - Interface version 2 extensions (`ready2`, `preferred_changed2`, and the
//!   image-description reference interface). The global is bound at version 1.
//!
//! ### Example
//!
//! ```no_run
//! # extern crate wayland_server;
//! use smithay::{
//!     output::Output,
//!     reexports::{
//!         wayland_protocols::wp::color_management::v1::server::wp_color_manager_v1::{Feature, Primaries, RenderIntent, TransferFunction},
//!         wayland_server::protocol::wl_surface::WlSurface,
//!     },
//!     wayland::color_management::{
//!         ColorManagementHandler, ColorManagementState, ImageDescription,
//!     },
//! };
//!
//! pub struct State {
//!     color_management_state: ColorManagementState,
//! }
//!
//! impl ColorManagementHandler for State {
//!     fn color_management_state(&mut self) -> &mut ColorManagementState {
//!         &mut self.color_management_state
//!     }
//! }
//! smithay::delegate_dispatch2!(State);
//!
//! let mut display = wayland_server::Display::<State>::new().unwrap();
//! let color_management_state = ColorManagementState::new::<State>(
//!     &display.handle(),
//!     [RenderIntent::Perceptual],
//!     [
//!         Feature::Parametric,
//!         Feature::SetMasteringDisplayPrimaries,
//!         Feature::ExtendedTargetVolume,
//!     ],
//!     [TransferFunction::Gamma22, TransferFunction::St2084Pq],
//!     [Primaries::Srgb, Primaries::Bt2020],
//! );
//!
//! let state = State { color_management_state };
//! ```

use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use tracing::warn;
use wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::WpColorManagementOutputV1,
    wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::{Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1},
    wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1,
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_info_v1::WpImageDescriptionInfoV1,
    wp_image_description_v1::WpImageDescriptionV1,
};
use wayland_server::{
    Dispatch, DisplayHandle, GlobalDispatch, Resource, Weak as WlWeak, backend::GlobalId,
    protocol::wl_surface::WlSurface,
};

use crate::{output::Output, utils::user_data::UserDataMap, wayland::GlobalData};

use super::compositor::{self, Cacheable};

mod dispatch;

#[cfg(test)]
mod tests;

/// Version of the color-management-v1 protocol that smithay currently binds.
///
/// Version 2 is bound: `ready2` and `preferred_changed2` carry the full 64-bit image
/// description id, which version 1 truncates to 32 bits.
///
/// `wp_image_description_reference_v1` is not produced — nothing in smithay hands a client a
/// reference — so `get_image_description` is rejected rather than implemented.
pub const COLOR_MANAGER_VERSION: u32 = 2;

/// Delegate type for the `wp_color_manager_v1` global and its child objects.
///
/// Compositors must call [`ColorManagementState::flush_pending_info`] once per event-loop
/// iteration, after dispatching clients, or clients that requested image-description
/// information will wait forever.
#[derive(Debug)]
pub struct ColorManagementState {
    global: GlobalId,
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug)]
struct Inner {
    /// `wp_image_description_info_v1` objects whose events have not been sent
    /// yet. See [`ColorManagementState::flush_pending_info`].
    pending_info: Vec<(WpImageDescriptionInfoV1, ImageDescription)>,
    /// Background ICC reads that have not delivered their result yet. Drained
    /// by [`ColorManagementState::flush_pending`].
    pending_icc: Vec<Arc<IccReadJob>>,
    /// Number of reader threads currently alive, bounded by
    /// [`MAX_CONCURRENT_ICC_READS`].
    active_icc_reads: Arc<AtomicUsize>,
    /// Invoked by reader threads when a result is ready, so an idle event loop
    /// wakes up and runs [`ColorManagementState::flush_pending`].
    icc_waker: Option<IccWaker>,
    supported_rendering_intents: HashSet<RenderIntent>,
    supported_features: HashSet<Feature>,
    supported_tf_named: HashSet<TransferFunction>,
    supported_primaries_named: HashSet<Primaries>,
    known_image_descriptions: HashMap<ImageDescriptionContents, Weak<ImageDescriptionInternal>>,
}

/// Newtype so `Inner` keeps deriving `Debug` despite the waker closure.
#[derive(Clone)]
struct IccWaker(Arc<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for IccWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IccWaker")
    }
}

impl Inner {
    fn intern(&mut self, contents: ImageDescriptionContents) -> ImageDescription {
        if let Some(existing) = self
            .known_image_descriptions
            .get(&contents)
            .and_then(Weak::upgrade)
        {
            return ImageDescription(existing);
        }
        let id = next_description_id();
        let arc = Arc::new(ImageDescriptionInternal {
            id,
            contents: contents.clone(),
            user_data: UserDataMap::new(),
        });
        self.known_image_descriptions
            .insert(contents, Arc::downgrade(&arc));
        ImageDescription(arc)
    }

    fn forget(&mut self, desc: &Arc<ImageDescriptionInternal>) {
        // Called when *one* protocol handle to `desc` is destroyed. Other
        // holders — protocol objects, cached surface state, output data — may
        // still be alive; evicting the intern entry while they are would hand
        // out a fresh identity for the same contents next time, so only drop
        // the entry when the destroyed handle was the last reference.
        //
        // At this point the strong count is at least 2: the destroyed
        // resource's user data (which `desc` borrows) plus the `live` upgrade
        // below. Anything above that is another holder.
        self.known_image_descriptions.retain(|_, weak| {
            match weak.upgrade() {
                Some(live) if Arc::ptr_eq(&live, desc) => Arc::strong_count(desc) > 2,
                // Different description, still alive: keep.
                Some(_) => true,
                // Dead entry: prune while we're here.
                None => false,
            }
        });
    }
}

/// Events initiated by clients interacting with the color manager.
pub trait ColorManagementHandler {
    /// Access to the protocol state.
    fn color_management_state(&mut self) -> &mut ColorManagementState;

    /// Resolve the image description currently advertised for `output`.
    ///
    /// The default consults [`ColorManagementState`] first and then falls back
    /// to [`Output::preferred_image_description`][crate::output::Output::preferred_image_description]
    /// so compositors that only populate the `Output` metadata still answer
    /// `wp_color_management_output_v1.get_image_description` queries.
    #[allow(unused_variables)]
    fn output_image_description(&mut self, output: &Output) -> Option<ImageDescription> {
        self.color_management_state().output_image_description(output)
    }

    /// Resolve the preferred image description currently advertised for
    /// `surface`.
    ///
    /// The default uses the per-surface value previously set through
    /// [`ColorManagementState::set_preferred_image_description`]. Compositors
    /// that derive the preference dynamically from routing state (for example
    /// the surface's current output) can override this.
    #[allow(unused_variables)]
    fn preferred_image_description(&mut self, surface: &WlSurface) -> Option<ImageDescription> {
        self.color_management_state().preferred_image_description(surface)
    }

    /// Verify an ICC profile provided by a client.
    ///
    /// Called once per ICC creator `create` request when the
    /// [`Feature::IccV2V4`] feature is advertised. The default rejects all
    /// ICC profiles (safe for compositors that do not yet parse ICC).
    #[allow(unused_variables)]
    fn verify_icc(&mut self, icc_data: &[u8]) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Image descriptions
// ---------------------------------------------------------------------------

static NEXT_DESCRIPTION_ID: AtomicU64 = AtomicU64::new(1);

fn next_description_id() -> u64 {
    // Spec: "Compositors must not recycle image description id numbers."
    //
    // Kept inside u32: a version-1 client receives the id through `ready` /
    // `preferred_changed`, which are u32, so a larger value would alias and two distinct
    // descriptions would look identical to it. Version 2 clients get the full width via
    // `ready2`, but the global still serves v1 clients.
    let id = NEXT_DESCRIPTION_ID.fetch_add(1, Ordering::Relaxed);
    if id > u32::MAX as u64 {
        warn!("image description ids exhausted the v1 u32 range; identities may collide");
        return u32::MAX as u64;
    }
    id
}

/// A reference-counted, immutable image description.
///
/// Returned from the build methods on [`ColorManagementState`] and from the
/// cached per-surface state. Cheap to clone (the underlying record is shared
/// via [`Arc`]).
#[derive(Debug, Clone)]
pub struct ImageDescription(Arc<ImageDescriptionInternal>);

impl ImageDescription {
    /// Compositor-wide unique identity, as required by the spec.
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// The colorimetric contents of this description.
    pub fn contents(&self) -> &ImageDescriptionContents {
        &self.0.contents
    }

    /// Optional user data attached to this image description.
    pub fn user_data(&self) -> &UserDataMap {
        &self.0.user_data
    }

    /// Convert this protocol-side handle into the renderer-facing
    /// [`RenderImageDescription`][`crate::utils::color::ImageDescription`].
    ///
    /// Returns [`None`] for ICC-based and Windows-scRGB descriptions —
    /// those require Phase 4+ renderer support that has not yet landed.
    /// The normal parametric path always returns [`Some`].
    pub fn to_render_description(&self) -> Option<crate::utils::color::ImageDescription> {
        render_description_from_contents(&self.0.contents)
    }
}

fn render_description_from_contents(
    contents: &ImageDescriptionContents,
) -> Option<crate::utils::color::ImageDescription> {
    use crate::utils::color as rc;
    let ImageDescriptionContents::Parametric(p) = contents else {
        return None;
    };

    let primaries = match p.primaries {
        PrimariesSelection::Named(named) => render_primaries_from_named(named)?,
        PrimariesSelection::Custom(c) => rc::Primaries::from_scaled(
            c.red_x, c.red_y, c.green_x, c.green_y, c.blue_x, c.blue_y, c.white_x, c.white_y,
        ),
    };
    let transfer_function = match p.transfer_function {
        TransferFunctionSelection::Named(named) => render_tf_from_named(named)?,
        TransferFunctionSelection::Power { eexp } => rc::TransferFunction::Power(eexp as f32 / 10_000.0),
    };
    let luminance = p.luminances.map(|l| rc::Luminance {
        min: l.min_lum_scaled as f32 / 10_000.0,
        max: l.max_lum as f32,
        reference: l.reference_lum as f32,
    });
    let mastering_display = match (p.mastering_display_primaries, p.mastering_luminance) {
        (Some(prim), Some((min_scaled, max))) => Some(rc::MasteringDisplay {
            primaries: rc::Primaries::from_scaled(
                prim.red_x,
                prim.red_y,
                prim.green_x,
                prim.green_y,
                prim.blue_x,
                prim.blue_y,
                prim.white_x,
                prim.white_y,
            ),
            luminance: rc::Luminance {
                min: min_scaled as f32 / 10_000.0,
                max: max as f32,
                // Reference white is not part of the mastering metadata in the protocol.
                reference: max as f32,
            },
        }),
        (Some(prim), None) => Some(rc::MasteringDisplay {
            primaries: rc::Primaries::from_scaled(
                prim.red_x,
                prim.red_y,
                prim.green_x,
                prim.green_y,
                prim.blue_x,
                prim.blue_y,
                prim.white_x,
                prim.white_y,
            ),
            luminance: rc::Luminance::HDR10,
        }),
        _ => None,
    };

    Some(rc::ImageDescription {
        primaries,
        transfer_function,
        luminance,
        mastering_display,
        max_cll: p.max_cll.map(|v| v as f32),
        max_fall: p.max_fall.map(|v| v as f32),
    })
}

fn render_primaries_from_named(named: Primaries) -> Option<crate::utils::color::Primaries> {
    use crate::utils::color as rc;
    // Values from BT.709, BT.601 PAL/NTSC, BT.2020, SMPTE ST 428, SMPTE RP 431,
    // SMPTE EG 432, ISO 12640 (Adobe RGB). PAL-M and generic-film use
    // Illuminant C (x=0.310, y=0.316).
    Some(match named {
        Primaries::Srgb => rc::Primaries::SRGB,
        Primaries::Bt2020 => rc::Primaries::BT2020,
        Primaries::DciP3 => rc::Primaries::DCI_P3,
        Primaries::DisplayP3 => rc::Primaries::DISPLAY_P3,
        Primaries::AdobeRgb => rc::Primaries::ADOBE_RGB,
        Primaries::PalM => rc::Primaries {
            red: (0.670, 0.330),
            green: (0.210, 0.710),
            blue: (0.140, 0.080),
            white: (0.310, 0.316),
        },
        Primaries::Pal => rc::Primaries {
            red: (0.640, 0.330),
            green: (0.290, 0.600),
            blue: (0.150, 0.060),
            white: (0.3127, 0.3290),
        },
        Primaries::Ntsc => rc::Primaries {
            red: (0.630, 0.340),
            green: (0.310, 0.595),
            blue: (0.155, 0.070),
            white: (0.3127, 0.3290),
        },
        Primaries::GenericFilm => rc::Primaries {
            red: (0.681, 0.319),
            green: (0.243, 0.692),
            blue: (0.145, 0.049),
            white: (0.310, 0.316),
        },
        Primaries::Cie1931Xyz => rc::Primaries {
            red: (1.0, 0.0),
            green: (0.0, 1.0),
            blue: (0.0, 0.0),
            white: (1.0 / 3.0, 1.0 / 3.0),
        },
        _ => return None,
    })
}

fn render_tf_from_named(named: TransferFunction) -> Option<crate::utils::color::TransferFunction> {
    use crate::utils::color as rc;
    Some(match named {
        TransferFunction::Bt1886 => rc::TransferFunction::Bt1886,
        TransferFunction::Gamma22 => rc::TransferFunction::Gamma22,
        TransferFunction::Gamma28 => rc::TransferFunction::Gamma28,
        TransferFunction::Srgb => rc::TransferFunction::Srgb,
        TransferFunction::ExtLinear => rc::TransferFunction::Linear,
        TransferFunction::St2084Pq => rc::TransferFunction::St2084Pq,
        TransferFunction::Hlg => rc::TransferFunction::Hlg,
        // Logarithmic / xvYCC / ST428 / CompoundPower_2_4 aren't exposed to
        // renderers in Phase 2 — they'd need dedicated shader paths. Fall
        // through for unknown / deprecated values too.
        _ => return None,
    })
}

fn primaries_selection_from_render(primaries: &crate::utils::color::Primaries) -> PrimariesSelection {
    use crate::utils::color::Primaries as RcPrimaries;

    let named = if *primaries == RcPrimaries::SRGB {
        Some(Primaries::Srgb)
    } else if *primaries == RcPrimaries::BT2020 {
        Some(Primaries::Bt2020)
    } else if *primaries == RcPrimaries::DCI_P3 {
        Some(Primaries::DciP3)
    } else if *primaries == RcPrimaries::DISPLAY_P3 {
        Some(Primaries::DisplayP3)
    } else if *primaries == RcPrimaries::ADOBE_RGB {
        Some(Primaries::AdobeRgb)
    } else {
        None
    };

    named
        .map(PrimariesSelection::Named)
        .unwrap_or_else(|| PrimariesSelection::Custom(chromaticity_coords_from_render(primaries)))
}

fn transfer_selection_from_render(tf: crate::utils::color::TransferFunction) -> TransferFunctionSelection {
    use crate::utils::color::TransferFunction as RcTf;

    match tf {
        RcTf::Bt1886 => TransferFunctionSelection::Named(TransferFunction::Bt1886),
        RcTf::Gamma22 => TransferFunctionSelection::Named(TransferFunction::Gamma22),
        RcTf::Gamma28 => TransferFunctionSelection::Named(TransferFunction::Gamma28),
        RcTf::Srgb => TransferFunctionSelection::Named(TransferFunction::Srgb),
        RcTf::Linear => TransferFunctionSelection::Named(TransferFunction::ExtLinear),
        RcTf::St2084Pq => TransferFunctionSelection::Named(TransferFunction::St2084Pq),
        RcTf::Hlg => TransferFunctionSelection::Named(TransferFunction::Hlg),
        RcTf::Power(exp) => TransferFunctionSelection::Power {
            eexp: (exp.clamp(1.0, 10.0) * 10_000.0).round() as u32,
        },
    }
}

fn chromaticity_coords_from_render(primaries: &crate::utils::color::Primaries) -> ChromaticityCoords {
    ChromaticityCoords {
        red_x: scale_xy(primaries.red.0),
        red_y: scale_xy(primaries.red.1),
        green_x: scale_xy(primaries.green.0),
        green_y: scale_xy(primaries.green.1),
        blue_x: scale_xy(primaries.blue.0),
        blue_y: scale_xy(primaries.blue.1),
        white_x: scale_xy(primaries.white.0),
        white_y: scale_xy(primaries.white.1),
    }
}

fn luminances_from_render(luminance: crate::utils::color::Luminance) -> Luminances {
    Luminances {
        min_lum_scaled: scale_luminance_min(luminance.min),
        max_lum: scale_luminance(luminance.max),
        reference_lum: scale_luminance(luminance.reference),
    }
}

fn scale_xy(value: f32) -> i32 {
    (value * 1_000_000.0).round() as i32
}

fn scale_luminance_min(value: f32) -> u32 {
    (value.max(0.0) * 10_000.0).round() as u32
}

fn scale_luminance(value: f32) -> u32 {
    value.max(0.0).round() as u32
}

fn parametric_from_render_description(
    description: &crate::utils::color::ImageDescription,
) -> ImageDescriptionParametric {
    ImageDescriptionParametric {
        primaries: primaries_selection_from_render(&description.primaries),
        transfer_function: transfer_selection_from_render(description.transfer_function),
        luminances: description.luminance.map(luminances_from_render),
        mastering_display_primaries: description
            .mastering_display
            .map(|display| chromaticity_coords_from_render(&display.primaries)),
        mastering_luminance: description.mastering_display.map(|display| {
            (
                scale_luminance_min(display.luminance.min),
                scale_luminance(display.luminance.max),
            )
        }),
        max_cll: description.max_cll.map(scale_luminance),
        max_fall: description.max_fall.map(scale_luminance),
    }
}

impl PartialEq for ImageDescription {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for ImageDescription {}

impl Hash for ImageDescription {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.id.hash(state);
    }
}

#[derive(Debug)]
pub(crate) struct ImageDescriptionInternal {
    id: u64,
    contents: ImageDescriptionContents,
    user_data: UserDataMap,
}

/// The parsed contents of an [`ImageDescription`].
///
/// Only the parametric variant is constructible in Phase 1. ICC and
/// Windows-scRGB descriptions require features that are not yet advertised.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ImageDescriptionContents {
    /// An ICC-profile-based description.
    Icc {
        /// ICC profile bytes (verified by [`ColorManagementHandler::verify_icc`]).
        data: Arc<[u8]>,
    },
    /// A parametric description built from named primaries + transfer function
    /// and optional HDR metadata.
    Parametric(ImageDescriptionParametric),
    /// The Windows-scRGB pre-defined description.
    WindowsScrgb,
}

/// Parametric image description parameters.
///
/// All CIE xy coordinates are `× 1_000_000` and all luminance `min_lum`
/// values are `× 10_000`, matching the wire encoding.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageDescriptionParametric {
    /// Primary color volume primaries.
    pub primaries: PrimariesSelection,
    /// Transfer characteristic.
    pub transfer_function: TransferFunctionSelection,
    /// Primary color volume luminance range + reference white.
    ///
    /// Unset by default; populated when the client sends `set_luminances` (gated
    /// behind [`Feature::SetLuminances`] and not yet accepted in this phase).
    pub luminances: Option<Luminances>,
    /// Mastering display primaries (target color volume corners).
    pub mastering_display_primaries: Option<ChromaticityCoords>,
    /// Mastering luminance range (`(min × 10_000, max)`).
    pub mastering_luminance: Option<(u32, u32)>,
    /// Maximum content light level, cd/m².
    pub max_cll: Option<u32>,
    /// Maximum frame-average light level, cd/m².
    pub max_fall: Option<u32>,
}

/// Primary color volume primaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrimariesSelection {
    /// A compositor-advertised named set.
    Named(Primaries),
    /// Explicit CIE xy coordinates (requires [`Feature::SetPrimaries`], not
    /// supported in Phase 1).
    Custom(ChromaticityCoords),
}

/// Transfer characteristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferFunctionSelection {
    /// A compositor-advertised named function.
    Named(TransferFunction),
    /// A power curve with `exponent = eexp / 10_000` (requires
    /// [`Feature::SetTfPower`], not supported in Phase 1).
    Power {
        /// Raw wire value `exponent * 10_000`, range `[10_000, 100_000]`.
        eexp: u32,
    },
}

/// CIE 1931 xy chromaticity coordinates, `× 1_000_000`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChromaticityCoords {
    /// Red x
    pub red_x: i32,
    /// Red y
    pub red_y: i32,
    /// Green x
    pub green_x: i32,
    /// Green y
    pub green_y: i32,
    /// Blue x
    pub blue_x: i32,
    /// Blue y
    pub blue_y: i32,
    /// White x
    pub white_x: i32,
    /// White y
    pub white_y: i32,
}

/// Primary color volume luminance + reference white.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Luminances {
    /// Minimum, `× 10_000` in cd/m².
    pub min_lum_scaled: u32,
    /// Maximum, cd/m².
    pub max_lum: u32,
    /// Reference white, cd/m².
    pub reference_lum: u32,
}

// ---------------------------------------------------------------------------
// Creator builders
// ---------------------------------------------------------------------------

/// State of an in-progress [`ImageDescriptionContents::Parametric`] build.
///
/// Mutated by the dispatch layer as the client issues `set_*` requests on
/// `wp_image_description_creator_params_v1`. Consumed by `create`.
#[derive(Debug, Default)]
pub struct ImageDescriptionParametricBuilder {
    primaries: Option<PrimariesSelection>,
    transfer_function: Option<TransferFunctionSelection>,
    luminances: Option<Luminances>,
    mastering_display_primaries: Option<ChromaticityCoords>,
    mastering_luminance: Option<(u32, u32)>,
    max_cll: Option<u32>,
    max_fall: Option<u32>,
}

impl ImageDescriptionParametricBuilder {
    /// Set the transfer function. Returns `true` if a value was already set
    /// (callers must raise an `already_set` protocol error in that case).
    pub fn set_transfer_function(&mut self, tf: TransferFunctionSelection) -> bool {
        let already = self.transfer_function.is_some();
        self.transfer_function = Some(tf);
        already
    }

    /// Set the primaries. Returns `true` if a value was already set.
    pub fn set_primaries(&mut self, primaries: PrimariesSelection) -> bool {
        let already = self.primaries.is_some();
        self.primaries = Some(primaries);
        already
    }

    /// Set the mastering display primaries. Returns `true` if already set.
    pub fn set_mastering_display_primaries(&mut self, coords: ChromaticityCoords) -> bool {
        let already = self.mastering_display_primaries.is_some();
        self.mastering_display_primaries = Some(coords);
        already
    }

    /// Set the mastering luminance range. Returns `true` if already set.
    pub fn set_mastering_luminance(&mut self, min_scaled: u32, max: u32) -> bool {
        let already = self.mastering_luminance.is_some();
        self.mastering_luminance = Some((min_scaled, max));
        already
    }

    /// Set max content light level. Returns `true` if already set.
    pub fn set_max_cll(&mut self, max_cll: u32) -> bool {
        let already = self.max_cll.is_some();
        self.max_cll = Some(max_cll);
        already
    }

    /// Set max frame-average light level. Returns `true` if already set.
    pub fn set_max_fall(&mut self, max_fall: u32) -> bool {
        let already = self.max_fall.is_some();
        self.max_fall = Some(max_fall);
        already
    }

    /// Consume the builder and produce a parametric description.
    ///
    /// Errors if the mandatory primaries or transfer function are missing,
    /// or if the parameter combination is inconsistent.
    pub fn build(self) -> Result<ImageDescriptionParametric, DescriptionError> {
        let primaries = self.primaries.ok_or(DescriptionError::IncompleteSet)?;
        let transfer_function = self.transfer_function.ok_or(DescriptionError::IncompleteSet)?;

        if let (Some(cll), Some(fall)) = (self.max_cll, self.max_fall) {
            if fall > cll {
                return Err(DescriptionError::InvalidLuminance);
            }
        }

        Ok(ImageDescriptionParametric {
            primaries,
            transfer_function,
            luminances: self.luminances,
            mastering_display_primaries: self.mastering_display_primaries,
            mastering_luminance: self.mastering_luminance,
            max_cll: self.max_cll,
            max_fall: self.max_fall,
        })
    }
}

/// State of an in-progress [`ImageDescriptionContents::Icc`] build.
///
/// Holds either inline profile bytes (compositor-side
/// [`ColorManagementState::build_icc`] path, or tests) or a handle to a
/// background read of a client-supplied fd (protocol path — the compositor
/// never performs client-fd I/O on the event-loop thread).
#[derive(Debug, Default)]
pub struct ImageDescriptionIccBuilder {
    source: Option<IccSource>,
}

#[derive(Debug)]
pub(crate) enum IccSource {
    /// Profile bytes available inline.
    Data(Vec<u8>),
    /// Profile being read from a client fd by a reader thread.
    Reading(Arc<IccReadJob>),
}

impl ImageDescriptionIccBuilder {
    /// Replace the ICC data. Returns `true` if data was already set.
    pub fn set_data(&mut self, data: Vec<u8>) -> bool {
        let already = self.source.is_some();
        self.source = Some(IccSource::Data(data));
        already
    }

    /// Attach a background read as the data source. Returns `true` if a
    /// source was already set.
    pub(crate) fn set_job(&mut self, job: Arc<IccReadJob>) -> bool {
        let already = self.source.is_some();
        self.source = Some(IccSource::Reading(job));
        already
    }

    /// Whether a data source (inline bytes or a running read) has been set.
    pub(crate) fn is_set(&self) -> bool {
        self.source.is_some()
    }

    /// Consume the builder and yield the configured source.
    pub(crate) fn take_source(self) -> Result<IccSource, DescriptionError> {
        self.source.ok_or(DescriptionError::IncompleteSet)
    }

    /// Consume the builder and produce the ICC contents.
    ///
    /// Only inline data (via [`ImageDescriptionIccBuilder::set_data`]) can be
    /// built synchronously; a builder driven by the protocol's background
    /// reader is consumed through the dispatch layer instead.
    pub fn build(self) -> Result<ImageDescriptionContents, DescriptionError> {
        match self.take_source()? {
            IccSource::Data(data) => Ok(ImageDescriptionContents::Icc { data: data.into() }),
            IccSource::Reading(_) => Err(DescriptionError::IncompleteSet),
        }
    }
}

// ---------------------------------------------------------------------------
// Background ICC file reader
// ---------------------------------------------------------------------------

/// Upper bound on concurrently running ICC reader threads.
///
/// A read from a hostile fd (for example an unprivileged FUSE mount whose
/// `read` never returns) parks its detached reader thread forever. The cap
/// bounds how many threads a malicious client can park; requests beyond it
/// fail with `wp_image_description_v1.failed(operating_system)` instead of
/// spawning more. Honest clients read one or two profiles at startup and
/// never come close.
const MAX_CONCURRENT_ICC_READS: usize = 8;

/// Why a background ICC read failed.
#[derive(Debug)]
pub(crate) enum IccReadError {
    /// The fd does not refer to a regular file (spec: `bad_fd`).
    NotRegularFile,
    /// `offset + length` exceeds the file size, or the file shrank while
    /// reading (spec: `out_of_file`).
    OutOfFile,
    /// An I/O error independent of the client
    /// (spec: `wp_image_description_v1.failed(operating_system)`).
    Io(std::io::Error),
    /// The [`MAX_CONCURRENT_ICC_READS`] cap was hit.
    TooManyReads,
}

/// State of one background ICC read, written by the reader thread.
#[derive(Debug)]
pub(crate) enum IccJobState {
    /// The reader thread has not finished yet.
    Running,
    /// The read finished; the result awaits processing by
    /// [`ColorManagementState::flush_pending`].
    Done(Result<Vec<u8>, IccReadError>),
    /// The result was taken and processed.
    Consumed,
}

/// A background ICC read tying the reader thread's result to the protocol
/// objects that need completing.
#[derive(Debug)]
pub(crate) struct IccReadJob {
    pub(crate) state: Mutex<IccJobState>,
    /// The creator, for the spec-mandated `bad_fd` / `out_of_file` protocol
    /// errors while it is still alive.
    pub(crate) creator: WlWeak<WpImageDescriptionCreatorIccV1>,
    /// The pending `wp_image_description_v1`, filled in by `create`.
    pub(crate) description: Mutex<Option<WlWeak<WpImageDescriptionV1>>>,
}

/// The reader-thread body: validate the fd and pull `length` bytes at
/// `offset`. Runs off the event loop; every fd syscall (including the fstat)
/// may block indefinitely on a hostile filesystem without affecting the
/// compositor.
pub(crate) fn read_icc_from_fd(
    mut file: std::fs::File,
    offset: u32,
    length: u32,
) -> Result<Vec<u8>, IccReadError> {
    use std::io::{Read, Seek, SeekFrom};

    let metadata = file.metadata().map_err(IccReadError::Io)?;
    if !metadata.is_file() {
        return Err(IccReadError::NotRegularFile);
    }
    if metadata.len() < offset as u64 + length as u64 {
        return Err(IccReadError::OutOfFile);
    }

    file.seek(SeekFrom::Start(offset as u64)).map_err(IccReadError::Io)?;
    let mut buf = vec![0u8; length as usize];
    file.read_exact(&mut buf).map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            IccReadError::OutOfFile
        } else {
            IccReadError::Io(err)
        }
    })?;
    Ok(buf)
}

/// User data of `wp_image_description_v1` objects created from an ICC creator
/// whose profile is delivered by the background reader.
///
/// The object starts out pending; [`ColorManagementState::flush_pending`]
/// moves it to ready (after [`ColorManagementHandler::verify_icc`]) or failed.
#[derive(Debug)]
pub struct IccImageDescriptionUserData {
    pub(crate) state: Mutex<IccDescriptionState>,
}

#[derive(Debug)]
pub(crate) enum IccDescriptionState {
    /// The background read has not completed yet.
    Pending,
    /// The profile was read, verified, and interned.
    Ready(ImageDescription),
    /// The read or verification failed; `failed` was sent.
    Failed,
}

impl IccImageDescriptionUserData {
    pub(crate) fn pending() -> Self {
        Self {
            state: Mutex::new(IccDescriptionState::Pending),
        }
    }

    /// The interned description, once ready.
    pub(crate) fn description(&self) -> Option<ImageDescription> {
        match &*self.state.lock().unwrap() {
            IccDescriptionState::Ready(desc) => Some(desc.clone()),
            _ => None,
        }
    }
}

/// Errors produced when validating a creator's parameter set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DescriptionError {
    /// A required parameter was not set.
    #[error("required parameter was not set")]
    IncompleteSet,
    /// The combination of parameters is not valid.
    #[error("invalid combination of parameters")]
    InconsistentSet,
    /// A luminance value or range was not valid.
    #[error("invalid luminance")]
    InvalidLuminance,
}

// ---------------------------------------------------------------------------
// Cached per-surface state
// ---------------------------------------------------------------------------

/// Double-buffered image description attached to a [`WlSurface`].
///
/// Accessible via [`compositor::with_states`]:
///
/// ```no_run
/// use smithay::wayland::compositor;
/// use smithay::wayland::color_management::ColorManagementSurfaceCachedState;
///
/// # let surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface = todo!();
/// compositor::with_states(&surface, |states| {
///     let mut cached = states.cached_state.get::<ColorManagementSurfaceCachedState>();
///     if let Some(description) = cached.current().image_description() {
///         dbg!(description.id());
///     }
/// });
/// ```
#[derive(Debug, Clone, Default)]
pub struct ColorManagementSurfaceCachedState {
    description: Option<ImageDescription>,
    render_intent: Option<RenderIntent>,
}

impl ColorManagementSurfaceCachedState {
    /// The committed image description, if any.
    pub fn image_description(&self) -> Option<&ImageDescription> {
        self.description.as_ref()
    }

    /// The committed rendering intent, if any.
    pub fn render_intent(&self) -> Option<RenderIntent> {
        self.render_intent
    }
}

impl Cacheable for ColorManagementSurfaceCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Data attached to a [`WlSurface`] while it has a live
/// `wp_color_management_surface_v1` object, used to enforce the
/// `surface_exists` protocol error on a second `get_surface` call and to keep
/// per-surface feedback objects reachable.
#[derive(Debug, Default)]
struct ColorManagementSurfaceData {
    inner: Mutex<ColorManagementSurfaceDataInner>,
}

#[derive(Debug, Default)]
struct ColorManagementSurfaceDataInner {
    is_surface_resource_attached: bool,
    preferred: Option<ImageDescription>,
    feedback_instances: Vec<WpColorManagementSurfaceFeedbackV1>,
}

#[derive(Debug, Default)]
struct ColorManagementOutputData {
    inner: Mutex<ColorManagementOutputDataInner>,
}

#[derive(Debug, Default)]
struct ColorManagementOutputDataInner {
    description: Option<ImageDescription>,
    instances: Vec<WpColorManagementOutputV1>,
}

/// Surface-side user data attached to a `wp_color_management_surface_v1`.
#[derive(Debug)]
pub struct ColorManagementSurfaceUserData(WlWeak<WlSurface>);

/// Surface-side user data attached to a `wp_color_management_surface_feedback_v1`.
#[derive(Debug)]
pub struct ColorManagementSurfaceFeedbackUserData(WlWeak<WlSurface>);

/// Output-side user data attached to a `wp_color_management_output_v1`.
#[derive(Debug)]
pub struct ColorManagementOutputUserData(Option<crate::output::WeakOutput>);

/// User data for a `wp_image_description_v1` object that is backed by a known
/// description and allows `get_information`.
#[derive(Debug)]
pub struct ImageDescriptionUserData {
    description: ImageDescription,
    allow_info: bool,
}

impl ImageDescriptionUserData {
    /// The image description this resource is bound to.
    pub fn description(&self) -> &ImageDescription {
        &self.description
    }

    /// Whether `get_information` is permitted on this resource.
    pub fn allow_info(&self) -> bool {
        self.allow_info
    }
}

// ---------------------------------------------------------------------------
// Public accessors
// ---------------------------------------------------------------------------

/// Returns the image description and rendering intent currently committed on
/// `surface`, if any.
pub fn get_surface_image_description(surface: &WlSurface) -> Option<(ImageDescription, RenderIntent)> {
    compositor::with_states(surface, |states| {
        let mut cached = states.cached_state.get::<ColorManagementSurfaceCachedState>();
        let current = cached.current();
        current
            .description
            .clone()
            .map(|desc| (desc, current.render_intent.unwrap_or(RenderIntent::Perceptual)))
    })
}

// ---------------------------------------------------------------------------
// ColorManagementState impl
// ---------------------------------------------------------------------------

impl ColorManagementState {
    /// Register a new `wp_color_manager_v1` global.
    ///
    /// `RenderIntent::Perceptual` is mandatory per the spec; the
    /// implementation logs a warning if it is missing from
    /// `supported_rendering_intents` but otherwise still registers it.
    ///
    /// `supported_features` controls which creator-side requests raise
    /// `unsupported_feature`. See the module-level docs for which features
    /// this phase actually honors.
    pub fn new<D>(
        display: &DisplayHandle,
        supported_rendering_intents: impl IntoIterator<Item = RenderIntent>,
        supported_features: impl IntoIterator<Item = Feature>,
        supported_tf_named: impl IntoIterator<Item = TransferFunction>,
        supported_primaries_named: impl IntoIterator<Item = Primaries>,
    ) -> Self
    where
        D: GlobalDispatch<WpColorManagerV1, GlobalData>
            + Dispatch<WpColorManagerV1, GlobalData>
            + Dispatch<WpColorManagementOutputV1, ColorManagementOutputUserData>
            + Dispatch<WpColorManagementSurfaceV1, ColorManagementSurfaceUserData>
            + Dispatch<WpColorManagementSurfaceFeedbackV1, ColorManagementSurfaceFeedbackUserData>
            + Dispatch<WpImageDescriptionV1, ImageDescriptionUserData>
            + Dispatch<WpImageDescriptionV1, IccImageDescriptionUserData>
            + Dispatch<WpImageDescriptionV1, GlobalData>
            + Dispatch<WpImageDescriptionInfoV1, GlobalData>
            + Dispatch<WpImageDescriptionCreatorIccV1, Mutex<Option<ImageDescriptionIccBuilder>>>
            + Dispatch<WpImageDescriptionCreatorParamsV1, Mutex<Option<ImageDescriptionParametricBuilder>>>
            + ColorManagementHandler
            + 'static,
    {
        let mut supported_rendering_intents: HashSet<RenderIntent> =
            supported_rendering_intents.into_iter().collect();
        if !supported_rendering_intents.contains(&RenderIntent::Perceptual) {
            warn!(
                "ColorManagementState: `RenderIntent::Perceptual` is required by the protocol; \
                 smithay is injecting it into the advertised intent set."
            );
            supported_rendering_intents.insert(RenderIntent::Perceptual);
        }

        let inner = Arc::new(Mutex::new(Inner {
            pending_info: Vec::new(),
            pending_icc: Vec::new(),
            active_icc_reads: Arc::new(AtomicUsize::new(0)),
            icc_waker: None,
            supported_rendering_intents,
            supported_features: supported_features.into_iter().collect(),
            supported_tf_named: supported_tf_named.into_iter().collect(),
            supported_primaries_named: supported_primaries_named.into_iter().collect(),
            known_image_descriptions: HashMap::new(),
        }));

        let global = display.create_global::<D, WpColorManagerV1, _>(COLOR_MANAGER_VERSION, GlobalData);

        ColorManagementState { global, inner }
    }

    /// Returns the `wp_color_manager_v1` global id.
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// Build (or return a cached) parametric [`ImageDescription`].
    ///
    /// Useful for constructing output / preferred-surface descriptions from
    /// compositor-side sources (EDID, configuration files, test fixtures).
    pub fn build_parametric(&self, parametric: ImageDescriptionParametric) -> ImageDescription {
        self.inner
            .lock()
            .unwrap()
            .intern(ImageDescriptionContents::Parametric(parametric))
    }

    /// Build (or return a cached) ICC [`ImageDescription`].
    pub fn build_icc(&self, data: Arc<[u8]>) -> ImageDescription {
        self.inner
            .lock()
            .unwrap()
            .intern(ImageDescriptionContents::Icc { data })
    }

    /// Build (or return a cached) parametric [`ImageDescription`] from a
    /// renderer-facing description.
    ///
    /// This is primarily useful for bridging compositor-side output metadata
    /// stored as [`crate::utils::color::ImageDescription`] into protocol
    /// objects returned by `wp_color_management_v1` queries.
    pub fn image_description_from_render_description(
        &self,
        description: crate::utils::color::ImageDescription,
    ) -> ImageDescription {
        self.build_parametric(parametric_from_render_description(&description))
    }

    /// Set the image description advertised for `output`.
    ///
    /// Stores the description in the output's user-data for later retrieval. If
    /// it differs from the one already advertised, sends
    /// `image_description_changed` to every live
    /// `wp_color_management_output_v1` bound to this output; re-setting the
    /// same description is a no-op, since the event notifies clients of a
    /// *change*.
    pub fn set_output_image_description(&self, output: &Output, description: ImageDescription) {
        if let Some(render_description) = description.to_render_description() {
            output.set_preferred_image_description(Some(render_description));
        }
        let data = output
            .user_data()
            .get_or_insert_threadsafe(ColorManagementOutputData::default);
        let instances: Vec<_> = {
            let mut inner = data.inner.lock().unwrap();
            // Descriptions are interned by contents, so this compares what the
            // client would observe, not just handle identity.
            if inner.description.as_ref() == Some(&description) {
                return;
            }
            inner.description = Some(description);
            inner.instances.iter().filter(|r| r.is_alive()).cloned().collect()
        };
        if instances.is_empty() {
            return;
        }
        for instance in &instances {
            instance.image_description_changed();
        }
        // Spec: `image_description_changed` is "followed by one wl_output.done
        // event common to output events across all extensions".
        output.send_done();
    }

    /// Returns the image description currently advertised for `output`, if
    /// any.
    ///
    /// This first consults the explicit protocol-side state populated by
    /// [`ColorManagementState::set_output_image_description`]. If that was not
    /// set, it falls back to [`Output::preferred_image_description`][crate::output::Output::preferred_image_description]
    /// and converts the renderer-facing metadata into a protocol object on the
    /// fly.
    pub fn output_image_description(&self, output: &Output) -> Option<ImageDescription> {
        output
            .user_data()
            .get::<ColorManagementOutputData>()
            .and_then(|data| data.inner.lock().unwrap().description.clone())
            .or_else(|| {
                output
                    .preferred_image_description()
                    .map(|description| self.image_description_from_render_description(description))
            })
    }

    /// Set the preferred image description advertised for `surface`.
    ///
    /// If it differs from the one already advertised, emits `preferred_changed`
    /// to every live `wp_color_management_surface_feedback_v1` attached to this
    /// surface; re-setting the same description is a no-op, since the event
    /// notifies clients of a *change*.
    pub fn set_preferred_image_description(&self, surface: &WlSurface, description: ImageDescription) {
        let (id, instances) = compositor::with_states(surface, |states| {
            let data = states
                .data_map
                .get_or_insert_threadsafe(ColorManagementSurfaceData::default);
            let mut inner = data.inner.lock().unwrap();
            // Descriptions are interned by contents, so this compares what the
            // client would observe, not just handle identity.
            if inner.preferred.as_ref() == Some(&description) {
                return (description.id(), Vec::new());
            }
            inner.preferred = Some(description.clone());
            let live: Vec<_> = inner
                .feedback_instances
                .iter()
                .filter(|r| r.is_alive())
                .cloned()
                .collect();
            (description.id(), live)
        });
        for feedback in instances {
            dispatch::send_preferred_changed(&feedback, id);
        }
    }

    /// Returns the preferred image description currently advertised for
    /// `surface`, if any.
    pub fn preferred_image_description(&self, surface: &WlSurface) -> Option<ImageDescription> {
        compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<ColorManagementSurfaceData>()
                .and_then(|data| data.inner.lock().unwrap().preferred.clone())
        })
    }
}

// ---------------------------------------------------------------------------
// Internal helpers for dispatch
// ---------------------------------------------------------------------------

impl ColorManagementSurfaceUserData {
    fn new(surface: &WlSurface) -> Self {
        Self(surface.downgrade())
    }

    fn surface(&self) -> Option<WlSurface> {
        self.0.upgrade().ok()
    }
}

impl ColorManagementSurfaceFeedbackUserData {
    fn new(surface: &WlSurface) -> Self {
        Self(surface.downgrade())
    }

    fn surface(&self) -> Option<WlSurface> {
        self.0.upgrade().ok()
    }
}

impl ColorManagementOutputUserData {
    fn new(output: &Output) -> Self {
        Self(Some(output.downgrade()))
    }

    /// Data for an object whose `wl_output` had no [`Output`]; `output()` yields `None`, so
    /// requests degrade exactly as they do for a destroyed output.
    fn inert() -> Self {
        Self(None)
    }

    fn output(&self) -> Option<Output> {
        self.0.as_ref()?.upgrade()
    }
}

impl ColorManagementState {
    /// Process queued protocol work: emit pending
    /// `wp_image_description_info_v1` events and complete finished background
    /// ICC reads (verification, interning, `ready` / `failed`).
    ///
    /// Call once per event-loop iteration, next to `flush_clients`. Register a
    /// waker with [`ColorManagementState::set_waker`] so an otherwise idle
    /// event loop wakes up when a reader thread finishes.
    ///
    /// A compositor that never calls this leaves clients waiting forever for
    /// image-description information and ICC `ready` events.
    pub fn flush_pending<D: ColorManagementHandler>(state: &mut D) {
        Self::flush_icc_reads(state);
        state.color_management_state().flush_pending_info();
    }

    /// Register the callback reader threads invoke when a background ICC read
    /// completes — typically `move || loop_signal.wakeup()` — so the
    /// compositor runs [`ColorManagementState::flush_pending`] promptly even
    /// while idle.
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        self.inner.lock().unwrap().icc_waker = Some(IccWaker(Arc::new(waker)));
    }

    /// Emit the queued `wp_image_description_info_v1` events.
    ///
    /// Prefer [`ColorManagementState::flush_pending`], which also completes
    /// background ICC reads; this method only covers the info half.
    ///
    /// The events cannot be sent from the `get_information` handler that
    /// creates the object: `wp_image_description_info_v1.done` is a
    /// *destructor* event, and the backend destroys the resource the moment it
    /// is sent — freeing the user-data allocation that the same backend writes
    /// the new object's data into once the handler returns. Sending it inline
    /// is a use-after-free (SIGSEGV in `resource_dispatcher`). Queueing the
    /// object and emitting after the callback has returned avoids that.
    pub fn flush_pending_info(&self) {
        let pending = std::mem::take(&mut self.inner.lock().unwrap().pending_info);
        for (info, description) in pending {
            if !info.is_alive() {
                continue;
            }
            dispatch::emit_description_info(&info, &description);
            // Destructor event: destroys `info`. Safe here — we are no longer
            // inside the request callback that created it.
            info.done();
        }
    }

    /// Start a background read of a client-supplied ICC fd.
    ///
    /// The returned job is registered with the pending queue; its result is
    /// picked up by [`ColorManagementState::flush_pending`] (or inline by the
    /// `create` handler if the read finishes first).
    pub(crate) fn spawn_icc_read(
        &self,
        creator: &WpImageDescriptionCreatorIccV1,
        file: std::fs::File,
        offset: u32,
        length: u32,
    ) -> Arc<IccReadJob> {
        let job = Arc::new(IccReadJob {
            state: Mutex::new(IccJobState::Running),
            creator: creator.downgrade(),
            description: Mutex::new(None),
        });

        let (waker, active) = {
            let mut inner = self.inner.lock().unwrap();
            inner.pending_icc.push(job.clone());
            (inner.icc_waker.clone(), inner.active_icc_reads.clone())
        };

        let permitted = active
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < MAX_CONCURRENT_ICC_READS).then_some(n + 1)
            })
            .is_ok();
        if !permitted {
            warn!("refusing ICC read: too many concurrent reader threads");
            *job.state.lock().unwrap() = IccJobState::Done(Err(IccReadError::TooManyReads));
            return job;
        }

        let thread_job = job.clone();
        let spawned = std::thread::Builder::new()
            .name("smithay-icc-read".into())
            .spawn(move || {
                let result = read_icc_from_fd(file, offset, length);
                *thread_job.state.lock().unwrap() = IccJobState::Done(result);
                active.fetch_sub(1, Ordering::SeqCst);
                if let Some(waker) = waker {
                    (waker.0)();
                }
            });
        if let Err(err) = spawned {
            self.inner
                .lock()
                .unwrap()
                .active_icc_reads
                .fetch_sub(1, Ordering::SeqCst);
            *job.state.lock().unwrap() = IccJobState::Done(Err(IccReadError::Io(err)));
        }
        job
    }

    /// Complete every finished background ICC read.
    fn flush_icc_reads<D: ColorManagementHandler>(state: &mut D) {
        let finished: Vec<Arc<IccReadJob>> = {
            let mut inner = state.color_management_state().inner.lock().unwrap();
            let mut finished = Vec::new();
            inner.pending_icc.retain(|job| match &*job.state.lock().unwrap() {
                IccJobState::Done(_) => {
                    finished.push(job.clone());
                    false
                }
                IccJobState::Consumed => false,
                // Still running: keep unless nothing can consume the result
                // any more (creator destroyed without `create`, or the pending
                // description already gone).
                IccJobState::Running => {
                    job.creator.upgrade().is_ok() || job.description.lock().unwrap().is_some()
                }
            });
            finished
        };
        for job in finished {
            complete_icc_job(state, &job);
        }
    }
}

/// Process one finished ICC read: verify, intern, and send `ready`, or map
/// the error to the spec's protocol errors / `failed` causes.
///
/// Also used inline by the `create` handler when the read finished before the
/// client issued `create`.
pub(crate) fn complete_icc_job<D: ColorManagementHandler>(state: &mut D, job: &IccReadJob) {
    use wp_image_description_v1::Cause;
    use wayland_protocols::wp::color_management::v1::server::{
        wp_image_description_creator_icc_v1, wp_image_description_v1,
    };

    let result = match std::mem::replace(&mut *job.state.lock().unwrap(), IccJobState::Consumed) {
        IccJobState::Done(result) => result,
        // Nothing to do (either still running or already processed); restore
        // the running marker in the former case is unnecessary — this is only
        // called for jobs observed as `Done`.
        other => {
            *job.state.lock().unwrap() = other;
            return;
        }
    };

    let resource = job
        .description
        .lock()
        .unwrap()
        .clone()
        .and_then(|weak| weak.upgrade().ok());

    match result {
        Ok(bytes) => {
            let Some(resource) = resource else {
                // Created-and-destroyed (or never created) while reading:
                // discard the bytes.
                return;
            };
            if !state.verify_icc(&bytes) {
                if let Some(data) = resource.data::<IccImageDescriptionUserData>() {
                    *data.state.lock().unwrap() = IccDescriptionState::Failed;
                }
                resource.failed(Cause::Unsupported, "compositor rejected ICC profile".into());
                return;
            }
            let description = state
                .color_management_state()
                .inner
                .lock()
                .unwrap()
                .intern(ImageDescriptionContents::Icc { data: bytes.into() });
            let id = description.id();
            if let Some(data) = resource.data::<IccImageDescriptionUserData>() {
                *data.state.lock().unwrap() = IccDescriptionState::Ready(description);
            }
            dispatch::send_ready(&resource, id);
        }
        Err(err) => {
            // The spec ties bad_fd / out_of_file to the creator; post them
            // there while it is still alive. Otherwise (creator consumed by
            // `create`) the description reports failed(operating_system).
            let creator = job.creator.upgrade().ok();
            match (&err, creator) {
                (IccReadError::NotRegularFile, Some(creator)) => creator.post_error(
                    wp_image_description_creator_icc_v1::Error::BadFd,
                    "ICC profile fd is not a regular file",
                ),
                (IccReadError::OutOfFile, Some(creator)) => creator.post_error(
                    wp_image_description_creator_icc_v1::Error::OutOfFile,
                    "offset + length exceeds the ICC file size",
                ),
                _ => {}
            }
            if let Some(resource) = resource {
                if let Some(data) = resource.data::<IccImageDescriptionUserData>() {
                    *data.state.lock().unwrap() = IccDescriptionState::Failed;
                }
                let message = match err {
                    IccReadError::NotRegularFile => "ICC profile fd is not a regular file".into(),
                    IccReadError::OutOfFile => "offset + length exceeds the ICC file size".into(),
                    IccReadError::TooManyReads => "too many concurrent ICC reads".into(),
                    IccReadError::Io(err) => format!("failed to read ICC file: {err}"),
                };
                resource.failed(Cause::OperatingSystem, message);
            }
        }
    }
}

/// Drop hook on the interned description table.
///
/// Called by the dispatch layer when the last `wp_image_description_v1`
/// referencing a description is destroyed. Visible for internal tests.
pub(crate) fn drop_description(state: &ColorManagementState, desc: &Arc<ImageDescriptionInternal>) {
    state.inner.lock().unwrap().forget(desc);
}
