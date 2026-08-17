use wayland_protocols::wp::color_representation::v1::server::{
    wp_color_representation_manager_v1::{self, WpColorRepresentationManagerV1},
    wp_color_representation_surface_v1::{self, WpColorRepresentationSurfaceV1},
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, New, Resource, WEnum, backend::ClientId};

use crate::wayland::{Dispatch2, GlobalData, GlobalDispatch2, compositor};

use super::{
    ColorRepresentationHandler, ColorRepresentationSurfaceCachedState, ColorRepresentationSurfaceData,
    ColorRepresentationSurfaceUserData,
};

impl<D> GlobalDispatch2<WpColorRepresentationManagerV1, D> for GlobalData
where
    D: Dispatch<WpColorRepresentationManagerV1, GlobalData> + ColorRepresentationHandler + 'static,
{
    fn bind(
        &self,
        state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorRepresentationManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, GlobalData);
        let inner = state.color_representation_state().inner.lock().unwrap();
        for alpha_mode in &inner.supported_alpha_modes {
            manager.supported_alpha_mode(*alpha_mode);
        }
        for (coeff, range) in &inner.supported_coefficients_and_ranges {
            manager.supported_coefficients_and_ranges(*coeff, *range);
        }
        manager.done();
    }
}

impl<D> Dispatch2<WpColorRepresentationManagerV1, D> for GlobalData
where
    D: Dispatch<WpColorRepresentationSurfaceV1, ColorRepresentationSurfaceUserData> + 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        manager: &WpColorRepresentationManagerV1,
        request: wp_color_representation_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_representation_manager_v1::Request::Destroy => {}
            wp_color_representation_manager_v1::Request::GetSurface { id, surface } => {
                let already_attached = compositor::with_states(&surface, |states| {
                    states
                        .data_map
                        .insert_if_missing_threadsafe(ColorRepresentationSurfaceData::default);
                    states
                        .data_map
                        .get::<ColorRepresentationSurfaceData>()
                        .unwrap()
                        .is_attached()
                });

                if already_attached {
                    manager.post_error(
                        wp_color_representation_manager_v1::Error::SurfaceExists,
                        "wl_surface already has a wp_color_representation_surface_v1 attached",
                    );
                    return;
                }

                let resource = data_init.init(id, ColorRepresentationSurfaceUserData::new(&surface));
                let hook_needed = compositor::with_states(&surface, |states| {
                    let data = states.data_map.get::<ColorRepresentationSurfaceData>().unwrap();
                    data.set_attached(Some(&resource));
                    data.hook_needed()
                });
                if hook_needed {
                    compositor::add_pre_commit_hook::<D, _>(&surface, pixel_format_pre_commit_hook);
                }
            }
            _ => {}
        }
    }
}

impl<D> Dispatch2<WpColorRepresentationSurfaceV1, D> for ColorRepresentationSurfaceUserData
where
    D: ColorRepresentationHandler + 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &WpColorRepresentationSurfaceV1,
        request: wp_color_representation_surface_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use wp_color_representation_surface_v1::Error as Err;

        // `set_alpha_mode` / `set_coefficients_and_range` / `set_chroma_location`
        // all fail with `inert` if the wl_surface was destroyed before the
        // client observed the destroyed notification.
        let surface = self.surface();

        match request {
            wp_color_representation_surface_v1::Request::Destroy => {
                if let Some(surface) = surface {
                    compositor::with_states(&surface, |states| {
                        if let Some(data) = states.data_map.get::<ColorRepresentationSurfaceData>() {
                            data.set_attached(None);
                        }
                        let mut cached = states.cached_state.get::<ColorRepresentationSurfaceCachedState>();
                        *cached.pending() = ColorRepresentationSurfaceCachedState::default();
                    });
                }
            }
            wp_color_representation_surface_v1::Request::SetAlphaMode { alpha_mode } => {
                let Some(surface) = surface else {
                    resource.post_error(Err::Inert, "wl_surface was destroyed");
                    return;
                };
                let mode = match alpha_mode {
                    WEnum::Value(v) => v,
                    WEnum::Unknown(raw) => {
                        resource.post_error(Err::AlphaMode, format!("unknown alpha mode {raw}"));
                        return;
                    }
                };
                let supported = state
                    .color_representation_state()
                    .inner
                    .lock()
                    .unwrap()
                    .supported_alpha_modes
                    .contains(&mode);
                if !supported {
                    resource.post_error(Err::AlphaMode, "unsupported alpha mode");
                    return;
                }
                compositor::with_states(&surface, |states| {
                    let mut cached = states.cached_state.get::<ColorRepresentationSurfaceCachedState>();
                    cached.pending().alpha_mode = Some(mode);
                });
            }
            wp_color_representation_surface_v1::Request::SetCoefficientsAndRange { coefficients, range } => {
                let Some(surface) = surface else {
                    resource.post_error(Err::Inert, "wl_surface was destroyed");
                    return;
                };
                let coefficients = match coefficients {
                    WEnum::Value(v) => v,
                    WEnum::Unknown(raw) => {
                        resource.post_error(Err::Coefficients, format!("unknown coefficients {raw}"));
                        return;
                    }
                };
                let range = match range {
                    WEnum::Value(v) => v,
                    WEnum::Unknown(raw) => {
                        resource.post_error(Err::Coefficients, format!("unknown range {raw}"));
                        return;
                    }
                };
                let supported = state
                    .color_representation_state()
                    .inner
                    .lock()
                    .unwrap()
                    .supported_coefficients_and_ranges
                    .contains(&(coefficients, range));
                if !supported {
                    resource.post_error(Err::Coefficients, "unsupported coefficients+range combination");
                    return;
                }
                compositor::with_states(&surface, |states| {
                    let mut cached = states.cached_state.get::<ColorRepresentationSurfaceCachedState>();
                    cached.pending().coefficients_and_range = Some((coefficients, range));
                });
            }
            wp_color_representation_surface_v1::Request::SetChromaLocation { chroma_location } => {
                let Some(surface) = surface else {
                    resource.post_error(Err::Inert, "wl_surface was destroyed");
                    return;
                };
                let loc = match chroma_location {
                    WEnum::Value(v) => v,
                    WEnum::Unknown(raw) => {
                        resource.post_error(Err::ChromaLocation, format!("unknown chroma location {raw}"));
                        return;
                    }
                };
                compositor::with_states(&surface, |states| {
                    let mut cached = states.cached_state.get::<ColorRepresentationSurfaceCachedState>();
                    cached.pending().chroma_location = Some(loc);
                });
            }
            _ => {}
        }
    }

    fn destroyed(&self, _state: &mut D, _client: ClientId, _resource: &WpColorRepresentationSurfaceV1) {
        if let Some(surface) = self.surface() {
            compositor::with_states(&surface, |states| {
                if let Some(data) = states.data_map.get::<ColorRepresentationSurfaceData>() {
                    data.set_attached(None);
                }
            });
        }
    }
}

/// The fourcc formats that carry YCbCr samples; everything else is treated as
/// RGB-like for the `pixel_format` compatibility check.
fn is_ycbcr_format(fourcc: crate::backend::allocator::Fourcc) -> bool {
    use crate::backend::allocator::Fourcc::*;
    matches!(
        fourcc,
        Ayuv | Nv12
            | Nv15
            | Nv16
            | Nv21
            | Nv24
            | Nv42
            | Nv61
            | P010
            | P012
            | P016
            | P210
            | Q401
            | Q410
            | Uyvy
            | Vuy101010
            | Vuy888
            | Vyuy
            | X0l0
            | X0l2
            | Xvyu2101010
            | Xvyu12_16161616
            | Xvyu16161616
            | Xyuv8888
            | Y0l0
            | Y0l2
            | Y210
            | Y212
            | Y216
            | Y410
            | Y412
            | Y416
            | Yuv410
            | Yuv411
            | Yuv420
            | Yuv420_8bit
            | Yuv420_10bit
            | Yuv422
            | Yuv444
            | Yuyv
            | Yvu410
            | Yvu411
            | Yvu420
            | Yvu422
            | Yvu444
            | Yvyu
    )
}

/// The fourcc of the buffer newly attached in this commit's pending state, if
/// it can be determined without a renderer.
fn pending_buffer_fourcc(
    states: &crate::wayland::compositor::SurfaceData,
) -> Option<crate::backend::allocator::Fourcc> {
    use crate::backend::allocator::Buffer as _;
    use crate::wayland::compositor::{BufferAssignment, SurfaceAttributes};

    let mut guard = states.cached_state.get::<SurfaceAttributes>();
    let Some(BufferAssignment::NewBuffer(buffer)) = guard.pending().buffer.as_ref() else {
        return None;
    };

    if let Ok(dmabuf) = crate::wayland::dmabuf::get_dmabuf(buffer) {
        return Some(dmabuf.format().code);
    }
    crate::wayland::shm::with_buffer_contents(buffer, |_, _, data| data.format)
        .ok()
        .and_then(crate::wayland::shm::shm_format_to_fourcc)
}

/// Commit-time validation required by the spec: non-identity coefficients are
/// only compatible with YCbCr pixel formats, and violations raise the
/// `pixel_format` protocol error when the state is applied.
fn pixel_format_pre_commit_hook<D: 'static>(
    _state: &mut D,
    _dh: &DisplayHandle,
    surface: &wayland_server::protocol::wl_surface::WlSurface,
) {
    compositor::with_states(surface, |states| {
        let Some(data) = states.data_map.get::<ColorRepresentationSurfaceData>() else {
            return;
        };
        let Some(resource) = data.resource() else {
            return;
        };

        let pending = *states
            .cached_state
            .get::<ColorRepresentationSurfaceCachedState>()
            .pending();
        let Some((coefficients, _)) = pending.coefficients_and_range() else {
            return;
        };
        if matches!(
            coefficients,
            wayland_protocols::wp::color_representation::v1::server::wp_color_representation_surface_v1::Coefficients::Identity
        ) {
            return;
        }

        // Buffers whose format we cannot inspect (EGL wl_buffers, or commits
        // that do not attach a new buffer) are given the benefit of the doubt.
        if let Some(fourcc) = pending_buffer_fourcc(states)
            && !is_ycbcr_format(fourcc)
        {
            resource.post_error(
                wp_color_representation_surface_v1::Error::PixelFormat,
                format!("coefficients {coefficients:?} are incompatible with pixel format {fourcc:?}"),
            );
        }
    });
}
