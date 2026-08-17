//! Implementation of the `wp_color_representation_v1` Wayland protocol
//!
//! Clients use this protocol to tell the compositor how to interpret the raw
//! buffer bytes attached to a surface: the alpha mode, YCbCr → RGB matrix
//! coefficients, quantization range, and chroma-siting for 4:2:0 YCbCr
//! formats. The protocol is mainly interesting for video players and
//! game streaming clients that attach YCbCr buffers.
//!
//! This phase exposes the state only — cached on the surface via
//! [`ColorRepresentationSurfaceCachedState`]. End-to-end honoring (GLES YCbCr
//! shader variants, DRM plane `COLOR_ENCODING` / `COLOR_RANGE`) follows in
//! later phases.
//!
//! ### Example
//!
//! ```no_run
//! # extern crate wayland_server;
//! use smithay::{
//!     reexports::wayland_protocols::wp::color_representation::v1::server::wp_color_representation_surface_v1::{AlphaMode, Coefficients, Range},
//!     wayland::color_representation::{
//!         ColorRepresentationHandler, ColorRepresentationState,
//!     },
//! };
//!
//! pub struct State {
//!     color_representation_state: ColorRepresentationState,
//! }
//! impl ColorRepresentationHandler for State {
//!     fn color_representation_state(&mut self) -> &mut ColorRepresentationState {
//!         &mut self.color_representation_state
//!     }
//! }
//! smithay::delegate_dispatch2!(State);
//!
//! let mut display = wayland_server::Display::<State>::new().unwrap();
//! let color_representation_state = ColorRepresentationState::new::<State>(
//!     &display.handle(),
//!     [AlphaMode::PremultipliedElectrical, AlphaMode::Straight],
//!     [
//!         (Coefficients::Identity, Range::Full),
//!         (Coefficients::Bt709, Range::Limited),
//!         (Coefficients::Bt2020, Range::Limited),
//!     ],
//! );
//!
//! let state = State { color_representation_state };
//! ```

use std::collections::HashSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use wayland_protocols::wp::color_representation::v1::server::{
    wp_color_representation_manager_v1::WpColorRepresentationManagerV1,
    wp_color_representation_surface_v1::{
        AlphaMode, ChromaLocation, Coefficients, Range, WpColorRepresentationSurfaceV1,
    },
};
use wayland_server::{
    Dispatch, DisplayHandle, GlobalDispatch, Resource, Weak, backend::GlobalId,
    protocol::wl_surface::WlSurface,
};

use super::compositor::Cacheable;

use crate::wayland::GlobalData;

mod dispatch;

#[cfg(test)]
mod tests;

/// Version of the color-representation-v1 protocol that smithay binds.
pub const COLOR_REPRESENTATION_VERSION: u32 = 1;

/// Events initiated by clients interacting with the color representation
/// manager.
pub trait ColorRepresentationHandler {
    /// Access to the protocol state.
    fn color_representation_state(&mut self) -> &mut ColorRepresentationState;
}

/// Delegate type for the `wp_color_representation_manager_v1` global and its
/// child objects.
#[derive(Debug)]
pub struct ColorRepresentationState {
    global: GlobalId,
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    supported_alpha_modes: HashSet<AlphaMode>,
    supported_coefficients_and_ranges: HashSet<(Coefficients, Range)>,
}

/// Double-buffered color representation state attached to a [`WlSurface`].
///
/// Populated as the client issues `set_alpha_mode`,
/// `set_coefficients_and_range`, and `set_chroma_location` requests, and
/// applied on `wl_surface.commit`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ColorRepresentationSurfaceCachedState {
    alpha_mode: Option<AlphaMode>,
    coefficients_and_range: Option<(Coefficients, Range)>,
    chroma_location: Option<ChromaLocation>,
}

impl ColorRepresentationSurfaceCachedState {
    /// The committed alpha mode, if any.
    ///
    /// When unset, the protocol defines the default as
    /// [`AlphaMode::PremultipliedElectrical`].
    pub fn alpha_mode(&self) -> Option<AlphaMode> {
        self.alpha_mode
    }

    /// The committed matrix coefficients + range combination, if any.
    pub fn coefficients_and_range(&self) -> Option<(Coefficients, Range)> {
        self.coefficients_and_range
    }

    /// The committed chroma sample location, if any.
    pub fn chroma_location(&self) -> Option<ChromaLocation> {
        self.chroma_location
    }

    /// The committed coefficients + range mapped to the renderer-facing
    /// [`ColorEncoding`](crate::utils::color::ColorEncoding) /
    /// [`ColorRange`](crate::utils::color::ColorRange) pair, if any.
    ///
    /// Coefficient sets without a dedicated renderer path are mapped to the
    /// closest match ([`Coefficients::Fcc`] / [`Coefficients::Smpte240`] to
    /// BT.601, [`Coefficients::Bt2020Cl`] / [`Coefficients::Ictcp`] to
    /// BT.2020); unknown future values conservatively to RGB.
    pub fn render_encoding_and_range(
        &self,
    ) -> Option<(crate::utils::color::ColorEncoding, crate::utils::color::ColorRange)> {
        use crate::utils::color as rc;
        self.coefficients_and_range.map(|(coefficients, range)| {
            let encoding = match coefficients {
                Coefficients::Identity => rc::ColorEncoding::Rgb,
                Coefficients::Bt709 => rc::ColorEncoding::Bt709,
                Coefficients::Bt601 | Coefficients::Fcc | Coefficients::Smpte240 => rc::ColorEncoding::Bt601,
                Coefficients::Bt2020 | Coefficients::Bt2020Cl | Coefficients::Ictcp => {
                    rc::ColorEncoding::Bt2020
                }
                _ => rc::ColorEncoding::Rgb,
            };
            let range = match range {
                Range::Limited => rc::ColorRange::Limited,
                _ => rc::ColorRange::Full,
            };
            (encoding, range)
        })
    }
}

impl Cacheable for ColorRepresentationSurfaceCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Data attached to a [`WlSurface`] while it has a live
/// `wp_color_representation_surface_v1` object.
#[derive(Debug, Default)]
pub(crate) struct ColorRepresentationSurfaceData {
    is_resource_attached: AtomicBool,
    /// Whether the commit-time `pixel_format` validation hook was installed.
    /// Hooks cannot be removed piecemeal, so it is added once per surface and
    /// stays inert while no resource is attached.
    hook_added: AtomicBool,
    /// The live resource, so the pre-commit hook can raise `pixel_format`.
    resource: Mutex<Option<Weak<WpColorRepresentationSurfaceV1>>>,
}

impl ColorRepresentationSurfaceData {
    pub(crate) fn set_attached(&self, resource: Option<&WpColorRepresentationSurfaceV1>) {
        self.is_resource_attached.store(resource.is_some(), Ordering::Release);
        *self.resource.lock().unwrap() = resource.map(|resource| resource.downgrade());
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.is_resource_attached.load(Ordering::Acquire)
    }

    /// Returns `true` exactly once per surface: when the pre-commit hook still
    /// has to be installed.
    pub(crate) fn hook_needed(&self) -> bool {
        !self.hook_added.swap(true, Ordering::AcqRel)
    }

    pub(crate) fn resource(&self) -> Option<WpColorRepresentationSurfaceV1> {
        self.resource
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|weak| weak.upgrade().ok())
    }
}

/// User data attached to a `wp_color_representation_surface_v1` resource.
#[derive(Debug)]
pub struct ColorRepresentationSurfaceUserData(Weak<WlSurface>);

impl ColorRepresentationSurfaceUserData {
    fn new(surface: &WlSurface) -> Self {
        Self(surface.downgrade())
    }

    fn surface(&self) -> Option<WlSurface> {
        self.0.upgrade().ok()
    }
}

impl ColorRepresentationState {
    /// Register a new `wp_color_representation_manager_v1` global.
    ///
    /// The advertised `supported_alpha_mode` and
    /// `supported_coefficients_and_ranges` events come from the iterators;
    /// clients can only select values present in these sets.
    pub fn new<D>(
        display: &DisplayHandle,
        supported_alpha_modes: impl IntoIterator<Item = AlphaMode>,
        supported_coefficients_and_ranges: impl IntoIterator<Item = (Coefficients, Range)>,
    ) -> Self
    where
        D: GlobalDispatch<WpColorRepresentationManagerV1, GlobalData>
            + Dispatch<WpColorRepresentationManagerV1, GlobalData>
            + Dispatch<WpColorRepresentationSurfaceV1, ColorRepresentationSurfaceUserData>
            + ColorRepresentationHandler
            + 'static,
    {
        let inner = Arc::new(Mutex::new(Inner {
            supported_alpha_modes: supported_alpha_modes.into_iter().collect(),
            supported_coefficients_and_ranges: supported_coefficients_and_ranges.into_iter().collect(),
        }));

        let global = display
            .create_global::<D, WpColorRepresentationManagerV1, _>(COLOR_REPRESENTATION_VERSION, GlobalData);

        ColorRepresentationState { global, inner }
    }

    /// Returns the `wp_color_representation_manager_v1` global id.
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }
}
