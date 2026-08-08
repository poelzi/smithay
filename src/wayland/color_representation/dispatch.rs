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
                    let data = states.data_map.get::<ColorRepresentationSurfaceData>().unwrap();
                    if data.is_attached() {
                        true
                    } else {
                        data.set_attached(true);
                        false
                    }
                });

                if already_attached {
                    manager.post_error(
                        wp_color_representation_manager_v1::Error::SurfaceExists,
                        "wl_surface already has a wp_color_representation_surface_v1 attached",
                    );
                    return;
                }

                data_init.init(id, ColorRepresentationSurfaceUserData::new(&surface));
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
                            data.set_attached(false);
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
                    data.set_attached(false);
                }
            });
        }
    }
}
