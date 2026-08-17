use std::sync::Mutex;

use tracing::{error, warn};
use wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
    wp_color_manager_v1::{self, Feature, Primaries, TransferFunction, WpColorManagerV1},
    wp_image_description_creator_icc_v1::{self, WpImageDescriptionCreatorIccV1},
    wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, New, Resource, WEnum, backend::ClientId};

use crate::{
    output::Output,
    wayland::{Dispatch2, GlobalData, GlobalDispatch2, compositor},
};

use super::{
    ChromaticityCoords, ColorManagementHandler, ColorManagementOutputData, ColorManagementOutputUserData,
    ColorManagementState, ColorManagementSurfaceCachedState, ColorManagementSurfaceData,
    ColorManagementSurfaceFeedbackUserData, ColorManagementSurfaceUserData, DescriptionError,
    ImageDescription, ImageDescriptionContents, ImageDescriptionIccBuilder,
    ImageDescriptionParametricBuilder, ImageDescriptionUserData, PrimariesSelection,
    TransferFunctionSelection,
};

// ---------------------------------------------------------------------------
// wp_color_manager_v1 global bind + dispatch
// ---------------------------------------------------------------------------

impl<D> GlobalDispatch2<WpColorManagerV1, D> for GlobalData
where
    D: Dispatch<WpColorManagerV1, GlobalData> + ColorManagementHandler + 'static,
{
    fn bind(
        &self,
        state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, GlobalData);
        let inner = state.color_management_state().inner.lock().unwrap();
        for intent in &inner.supported_rendering_intents {
            manager.supported_intent(*intent);
        }
        for feature in &inner.supported_features {
            manager.supported_feature(*feature);
        }
        for tf in &inner.supported_tf_named {
            manager.supported_tf_named(*tf);
        }
        for primaries in &inner.supported_primaries_named {
            manager.supported_primaries_named(*primaries);
        }
        manager.done();
    }
}

impl<D> Dispatch2<WpColorManagerV1, D> for GlobalData
where
    D: Dispatch<WpColorManagementOutputV1, ColorManagementOutputUserData>
        + Dispatch<WpColorManagementSurfaceV1, ColorManagementSurfaceUserData>
        + Dispatch<WpColorManagementSurfaceFeedbackV1, ColorManagementSurfaceFeedbackUserData>
        + Dispatch<WpImageDescriptionCreatorIccV1, Mutex<Option<ImageDescriptionIccBuilder>>>
        + Dispatch<WpImageDescriptionCreatorParamsV1, Mutex<Option<ImageDescriptionParametricBuilder>>>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        manager: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_manager_v1::Request::Destroy => {}
            wp_color_manager_v1::Request::GetOutput { id, output } => {
                let Some(output) = Output::from_resource(&output) else {
                    // Not a protocol error: the spec defines no error for an unmapped
                    // wl_output. Give the client an inert object rather than killing it.
                    warn!("wp_color_manager_v1.get_output on a wl_output with no Output");
                    data_init.init(id, ColorManagementOutputUserData::inert());
                    return;
                };

                let color_output = output
                    .user_data()
                    .get_or_insert_threadsafe(ColorManagementOutputData::default);
                let instance = data_init.init(id, ColorManagementOutputUserData::new(&output));
                if state.output_image_description(&output).is_some() {
                    instance.image_description_changed();
                }
                color_output.inner.lock().unwrap().instances.push(instance);
            }
            wp_color_manager_v1::Request::GetSurface { id, surface } => {
                let already_attached = compositor::with_states(&surface, |states| {
                    let data = states
                        .data_map
                        .get_or_insert_threadsafe(ColorManagementSurfaceData::default);
                    let mut inner = data.inner.lock().unwrap();
                    if inner.is_surface_resource_attached {
                        return true;
                    }
                    inner.is_surface_resource_attached = true;
                    false
                });

                if already_attached {
                    manager.post_error(
                        wp_color_manager_v1::Error::SurfaceExists,
                        "wl_surface already has a wp_color_management_surface_v1 attached",
                    );
                    return;
                }

                data_init.init(id, ColorManagementSurfaceUserData::new(&surface));
            }
            wp_color_manager_v1::Request::GetSurfaceFeedback { id, surface } => {
                // Feedback objects do not take the "one per surface" slot - a
                // client can create as many as it likes.
                let instance = data_init.init(id, ColorManagementSurfaceFeedbackUserData::new(&surface));
                if let Some(description) = state.preferred_image_description(&surface) {
                    send_preferred_changed(&instance, description.id());
                }
                compositor::with_states(&surface, |states| {
                    let data = states
                        .data_map
                        .get_or_insert_threadsafe(ColorManagementSurfaceData::default);
                    data.inner.lock().unwrap().feedback_instances.push(instance);
                });
            }
            wp_color_manager_v1::Request::CreateIccCreator { obj } => {
                let cms = state.color_management_state();
                if !cms
                    .inner
                    .lock()
                    .unwrap()
                    .supported_features
                    .contains(&Feature::IccV2V4)
                {
                    manager.post_error(
                        wp_color_manager_v1::Error::UnsupportedFeature,
                        "ICC-based image descriptions are not supported",
                    );
                    return;
                }
                data_init.init(obj, Mutex::new(Some(ImageDescriptionIccBuilder::default())));
            }
            wp_color_manager_v1::Request::CreateParametricCreator { obj } => {
                let cms = state.color_management_state();
                if !cms
                    .inner
                    .lock()
                    .unwrap()
                    .supported_features
                    .contains(&Feature::Parametric)
                {
                    manager.post_error(
                        wp_color_manager_v1::Error::UnsupportedFeature,
                        "parametric image descriptions are not supported",
                    );
                    return;
                }
                data_init.init(
                    obj,
                    Mutex::new(Some(ImageDescriptionParametricBuilder::default())),
                );
            }
            // A version-1 request we do not implement. It carries a `new_id`, so it cannot
            // fall through to the catch-all below: leaving the object uninitialised makes
            // wayland-backend panic ("did not provide any object data") while the client is
            // alive, which lets any client abort the compositor. Posting the error kills the
            // client, and the backend then accepts the missing object data.
            // Version 2. We never hand out a `wp_image_description_reference_v1`, so a
            // client cannot hold one — but the request carries a `new_id`, and an
            // unhandled one panics the backend, so it needs an explicit arm.
            wp_color_manager_v1::Request::GetImageDescription { .. } => {
                manager.post_error(
                    wp_color_manager_v1::Error::UnsupportedFeature,
                    "image description references are not supported",
                );
            }
            wp_color_manager_v1::Request::CreateWindowsScrgb { .. } => {
                manager.post_error(
                    wp_color_manager_v1::Error::UnsupportedFeature,
                    "windows_scrgb image descriptions are not supported",
                );
            }
            _ => {
                warn!("Unknown wp_color_manager_v1 request: {request:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// wp_color_management_output_v1
// ---------------------------------------------------------------------------

impl<D> Dispatch2<WpColorManagementOutputV1, D> for ColorManagementOutputUserData
where
    D: Dispatch<WpImageDescriptionV1, ImageDescriptionUserData>
        + Dispatch<WpImageDescriptionV1, GlobalData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        _resource: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_management_output_v1::Request::Destroy => {}
            wp_color_management_output_v1::Request::GetImageDescription { image_description } => {
                let Some(output) = self.output() else {
                    let desc = data_init.init(image_description, GlobalData);
                    desc.failed(
                        wp_image_description_v1::Cause::NoOutput,
                        "output no longer exists".into(),
                    );
                    return;
                };

                // Every output has an implicit sRGB description until the
                // compositor configures something else. The protocol requires
                // this request to produce a ready description immediately.
                let description = _state.output_image_description(&output).unwrap_or_else(|| {
                    _state
                        .color_management_state()
                        .image_description_from_render_description(
                            crate::utils::color::ImageDescription::SRGB,
                        )
                });
                let id = description.id();
                let instance = data_init.init(
                    image_description,
                    ImageDescriptionUserData {
                        description,
                        allow_info: true,
                    },
                );
                send_ready(&instance, id);
            }
            _ => {}
        }
    }

    fn destroyed(&self, _state: &mut D, _client: ClientId, resource: &WpColorManagementOutputV1) {
        if let Some(output) = self.output() {
            if let Some(color_output) = output.user_data().get::<ColorManagementOutputData>() {
                color_output
                    .inner
                    .lock()
                    .unwrap()
                    .instances
                    .retain(|i| i != resource);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// wp_color_management_surface_v1
// ---------------------------------------------------------------------------

impl<D> Dispatch2<WpColorManagementSurfaceV1, D> for ColorManagementSurfaceUserData
where
    D: ColorManagementHandler + 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_management_surface_v1::Request::Destroy => {
                if let Some(surface) = self.surface() {
                    compositor::with_states(&surface, |states| {
                        if let Some(data) = states.data_map.get::<ColorManagementSurfaceData>() {
                            data.inner.lock().unwrap().is_surface_resource_attached = false;
                        }
                        let mut cached = states.cached_state.get::<ColorManagementSurfaceCachedState>();
                        *cached.pending() = ColorManagementSurfaceCachedState::default();
                    });
                }
            }
            wp_color_management_surface_v1::Request::SetImageDescription {
                image_description,
                render_intent,
            } => {
                let Some(surface) = self.surface() else {
                    resource.post_error(
                        wp_color_management_surface_v1::Error::Inert,
                        "wl_surface was destroyed",
                    );
                    return;
                };

                let Some(desc_data) = image_description.data::<ImageDescriptionUserData>() else {
                    resource.post_error(
                        wp_color_management_surface_v1::Error::ImageDescription,
                        "image description is not ready",
                    );
                    return;
                };

                let intent = match render_intent {
                    WEnum::Value(v) => v,
                    WEnum::Unknown(raw) => {
                        resource.post_error(
                            wp_color_management_surface_v1::Error::RenderIntent,
                            format!("unknown rendering intent {raw}"),
                        );
                        return;
                    }
                };

                let supported = state
                    .color_management_state()
                    .inner
                    .lock()
                    .unwrap()
                    .supported_rendering_intents
                    .contains(&intent);
                if !supported {
                    resource.post_error(
                        wp_color_management_surface_v1::Error::RenderIntent,
                        format!("rendering intent {intent:?} is not supported"),
                    );
                    return;
                }

                let description = desc_data.description.clone();
                compositor::with_states(&surface, |states| {
                    let mut cached = states.cached_state.get::<ColorManagementSurfaceCachedState>();
                    *cached.pending() = ColorManagementSurfaceCachedState {
                        description: Some(description),
                        render_intent: Some(intent),
                    };
                });
            }
            wp_color_management_surface_v1::Request::UnsetImageDescription => {
                let Some(surface) = self.surface() else {
                    resource.post_error(
                        wp_color_management_surface_v1::Error::Inert,
                        "wl_surface was destroyed",
                    );
                    return;
                };

                compositor::with_states(&surface, |states| {
                    let mut cached = states.cached_state.get::<ColorManagementSurfaceCachedState>();
                    *cached.pending() = ColorManagementSurfaceCachedState::default();
                });
            }
            _ => {}
        }
    }

    fn destroyed(&self, _state: &mut D, _client: ClientId, _resource: &WpColorManagementSurfaceV1) {
        if let Some(surface) = self.surface() {
            compositor::with_states(&surface, |states| {
                if let Some(data) = states.data_map.get::<ColorManagementSurfaceData>() {
                    data.inner.lock().unwrap().is_surface_resource_attached = false;
                }
            });
        }
    }
}

// ---------------------------------------------------------------------------
// wp_color_management_surface_feedback_v1
// ---------------------------------------------------------------------------

impl<D> Dispatch2<WpColorManagementSurfaceFeedbackV1, D> for ColorManagementSurfaceFeedbackUserData
where
    D: Dispatch<WpImageDescriptionV1, ImageDescriptionUserData>
        + Dispatch<WpImageDescriptionV1, GlobalData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        resource: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_management_surface_feedback_v1::Request::Destroy => {}
            wp_color_management_surface_feedback_v1::Request::GetPreferred { image_description } => {
                let Some(surface) = self.surface() else {
                    resource.post_error(
                        wp_color_management_surface_feedback_v1::Error::Inert,
                        "wl_surface was destroyed",
                    );
                    return;
                };

                // The spec requires this request to immediately deliver a ready
                // description; `failed` is only allowed for the low-version
                // case. Fall back to sRGB (like the output-side
                // get_image_description) when the compositor has not configured
                // a preference yet.
                let description = _state.preferred_image_description(&surface).unwrap_or_else(|| {
                    _state
                        .color_management_state()
                        .image_description_from_render_description(
                            crate::utils::color::ImageDescription::SRGB,
                        )
                });

                let id = description.id();
                let instance = data_init.init(
                    image_description,
                    ImageDescriptionUserData {
                        description,
                        allow_info: true,
                    },
                );
                send_ready(&instance, id);
            }
            wp_color_management_surface_feedback_v1::Request::GetPreferredParametric {
                image_description,
            } => {
                let Some(surface) = self.surface() else {
                    resource.post_error(
                        wp_color_management_surface_feedback_v1::Error::Inert,
                        "wl_surface was destroyed",
                    );
                    return;
                };

                // Same mandatory-ready contract as get_preferred above.
                let preferred = _state.preferred_image_description(&surface).unwrap_or_else(|| {
                    _state
                        .color_management_state()
                        .image_description_from_render_description(
                            crate::utils::color::ImageDescription::SRGB,
                        )
                });

                let description = if matches!(preferred.contents(), ImageDescriptionContents::Parametric(_)) {
                    preferred
                } else {
                    // ICC data cannot in general be losslessly reduced to the
                    // parametric protocol model. Select a safe parametric
                    // preference instead of violating this request's guarantee.
                    let render_description = preferred
                        .to_render_description()
                        .unwrap_or(crate::utils::color::ImageDescription::SRGB);
                    _state
                        .color_management_state()
                        .image_description_from_render_description(render_description)
                };
                let id = description.id();
                let instance = data_init.init(
                    image_description,
                    ImageDescriptionUserData {
                        description,
                        allow_info: true,
                    },
                );
                send_ready(&instance, id);
            }
            _ => {}
        }
    }

    fn destroyed(&self, _state: &mut D, _client: ClientId, resource: &WpColorManagementSurfaceFeedbackV1) {
        if let Some(surface) = self.surface() {
            compositor::with_states(&surface, |states| {
                if let Some(data) = states.data_map.get::<ColorManagementSurfaceData>() {
                    data.inner
                        .lock()
                        .unwrap()
                        .feedback_instances
                        .retain(|i| i != resource);
                }
            });
        }
    }
}

// ---------------------------------------------------------------------------
// wp_image_description_v1
// ---------------------------------------------------------------------------

impl<D> Dispatch2<WpImageDescriptionV1, D> for ImageDescriptionUserData
where
    D: Dispatch<WpImageDescriptionInfoV1, GlobalData> + ColorManagementHandler + 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        resource: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_image_description_v1::Request::Destroy => {}
            wp_image_description_v1::Request::GetInformation { information } => {
                if !self.allow_info {
                    resource.post_error(
                        wp_image_description_v1::Error::NoInformation,
                        "get_information is not allowed on this image description object",
                    );
                    return;
                }
                let info = data_init.init(information, GlobalData);
                // Queue rather than emit: `done` is a destructor event, and
                // sending it here would free the object's user data before the
                // backend finishes initialising it. Flushed by
                // `ColorManagementState::flush_pending_info`.
                _state
                    .color_management_state()
                    .inner
                    .lock()
                    .unwrap()
                    .pending_info
                    .push((info, self.description.clone()));
            }
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, _resource: &WpImageDescriptionV1) {
        // When the last protocol reference to a description is dropped the
        // shared record will drop naturally through Arc; remove the weak entry
        // from the de-dup cache so identities can age out.
        super::drop_description(state.color_management_state(), &self.description.0);
    }
}

impl<D> Dispatch2<WpImageDescriptionV1, D> for GlobalData
where
    D: ColorManagementHandler + 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        resource: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_image_description_v1::Request::Destroy => {}
            _ => resource.post_error(
                wp_image_description_v1::Error::NotReady,
                "image description object had already failed",
            ),
        }
    }
}

impl<D> Dispatch2<WpImageDescriptionInfoV1, D> for GlobalData
where
    D: ColorManagementHandler + 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        _resource: &WpImageDescriptionInfoV1,
        _request: wp_image_description_info_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // wp_image_description_info_v1 has no incoming requests.
    }
}

// ---------------------------------------------------------------------------
// wp_image_description_creator_icc_v1
// ---------------------------------------------------------------------------

impl<D> Dispatch2<WpImageDescriptionCreatorIccV1, D> for Mutex<Option<ImageDescriptionIccBuilder>>
where
    D: Dispatch<WpImageDescriptionV1, ImageDescriptionUserData>
        + Dispatch<WpImageDescriptionV1, GlobalData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &WpImageDescriptionCreatorIccV1,
        request: wp_image_description_creator_icc_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_image_description_creator_icc_v1::Request::SetIccFile {
                icc_profile,
                offset,
                length,
            } => {
                if !(1..=32 * 1024 * 1024).contains(&length) {
                    resource.post_error(
                        wp_image_description_creator_icc_v1::Error::BadSize,
                        "ICC profile length out of range (0 < len <= 32 MiB)",
                    );
                    return;
                }

                let mut guard = self.lock().unwrap();
                let Some(builder) = guard.as_mut() else {
                    // Spec: creator is destroyed by `create`; receiving any other
                    // request after that means the client re-used a destroyed id.
                    return;
                };

                let file_bytes = match read_icc_file(icc_profile, offset, length) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        resource.post_error(
                            wp_image_description_creator_icc_v1::Error::BadFd,
                            format!("failed to read ICC file: {err}"),
                        );
                        return;
                    }
                };

                if builder.set_data(file_bytes) {
                    resource.post_error(
                        wp_image_description_creator_icc_v1::Error::AlreadySet,
                        "ICC file was already set",
                    );
                }
            }
            wp_image_description_creator_icc_v1::Request::Create { image_description } => {
                let mut guard = self.lock().unwrap();
                let Some(builder) = guard.take() else {
                    return;
                };

                let contents = match builder.build() {
                    Ok(c) => c,
                    Err(DescriptionError::IncompleteSet) => {
                        resource.post_error(
                            wp_image_description_creator_icc_v1::Error::IncompleteSet,
                            "ICC file was not set",
                        );
                        return;
                    }
                    Err(err) => {
                        resource.post_error(
                            wp_image_description_creator_icc_v1::Error::IncompleteSet,
                            format!("ICC creation failed: {err}"),
                        );
                        return;
                    }
                };

                let icc_bytes = match &contents {
                    ImageDescriptionContents::Icc { data } => data.clone(),
                    _ => unreachable!("IccBuilder only produces Icc contents"),
                };

                if !state.verify_icc(&icc_bytes) {
                    let failed = data_init.init(image_description, GlobalData);
                    failed.failed(
                        wp_image_description_v1::Cause::Unsupported,
                        "compositor rejected ICC profile".into(),
                    );
                    return;
                }

                let description = state
                    .color_management_state()
                    .inner
                    .lock()
                    .unwrap()
                    .intern(contents);
                let id = description.id();
                let instance = data_init.init(
                    image_description,
                    ImageDescriptionUserData {
                        description,
                        allow_info: false,
                    },
                );
                send_ready(&instance, id);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// wp_image_description_creator_params_v1
// ---------------------------------------------------------------------------

impl<D> Dispatch2<WpImageDescriptionCreatorParamsV1, D> for Mutex<Option<ImageDescriptionParametricBuilder>>
where
    D: Dispatch<WpImageDescriptionV1, ImageDescriptionUserData>
        + Dispatch<WpImageDescriptionV1, GlobalData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use wp_image_description_creator_params_v1::Error as Err;

        match request {
            wp_image_description_creator_params_v1::Request::SetTfNamed { tf } => {
                with_builder(self, resource, |builder| {
                    let tf = match tf {
                        WEnum::Value(v) => v,
                        WEnum::Unknown(raw) => {
                            resource.post_error(Err::InvalidTf, format!("unknown transfer function {raw}"));
                            return;
                        }
                    };
                    if !is_tf_supported(state.color_management_state(), tf) {
                        resource.post_error(Err::InvalidTf, "unsupported transfer function");
                        return;
                    }
                    if builder.set_transfer_function(TransferFunctionSelection::Named(tf)) {
                        resource.post_error(Err::AlreadySet, "transfer function already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::SetTfPower { eexp } => {
                with_builder(self, resource, |builder| {
                    if !is_feature_supported(state.color_management_state(), Feature::SetTfPower) {
                        resource.post_error(Err::UnsupportedFeature, "set_tf_power is not supported");
                        return;
                    }
                    // Spec: exponent in [1.0, 10.0] -> [10_000, 100_000].
                    if !(10_000..=100_000).contains(&eexp) {
                        resource.post_error(Err::InvalidTf, "power exponent out of range");
                        return;
                    }
                    if builder.set_transfer_function(TransferFunctionSelection::Power { eexp }) {
                        resource.post_error(Err::AlreadySet, "transfer function already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::SetPrimariesNamed { primaries } => {
                with_builder(self, resource, |builder| {
                    let primaries = match primaries {
                        WEnum::Value(v) => v,
                        WEnum::Unknown(raw) => {
                            resource
                                .post_error(Err::InvalidPrimariesNamed, format!("unknown primaries {raw}"));
                            return;
                        }
                    };
                    if !is_primaries_supported(state.color_management_state(), primaries) {
                        resource.post_error(Err::InvalidPrimariesNamed, "unsupported primaries");
                        return;
                    }
                    if builder.set_primaries(PrimariesSelection::Named(primaries)) {
                        resource.post_error(Err::AlreadySet, "primaries already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::SetPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                with_builder(self, resource, |builder| {
                    if !is_feature_supported(state.color_management_state(), Feature::SetPrimaries) {
                        resource.post_error(Err::UnsupportedFeature, "set_primaries is not supported");
                        return;
                    }
                    if builder.set_primaries(PrimariesSelection::Custom(ChromaticityCoords {
                        red_x: r_x,
                        red_y: r_y,
                        green_x: g_x,
                        green_y: g_y,
                        blue_x: b_x,
                        blue_y: b_y,
                        white_x: w_x,
                        white_y: w_y,
                    })) {
                        resource.post_error(Err::AlreadySet, "primaries already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::SetLuminances {
                min_lum,
                max_lum,
                reference_lum,
            } => {
                with_builder(self, resource, |builder| {
                    if !is_feature_supported(state.color_management_state(), Feature::SetLuminances) {
                        resource.post_error(Err::UnsupportedFeature, "set_luminances is not supported");
                        return;
                    }
                    // Spec: max/reference must be strictly greater than min
                    // (min is * 10_000, the others are unscaled).
                    // u64: `max_lum * 10_000` overflows u32 above ~429_496, and both
                    // values come straight from the client.
                    if (max_lum as u64) * 10_000 <= min_lum as u64
                        || (reference_lum as u64) * 10_000 <= min_lum as u64
                    {
                        resource.post_error(Err::InvalidLuminance, "invalid luminance range");
                        return;
                    }
                    if builder.luminances.is_some() {
                        resource.post_error(Err::AlreadySet, "luminances already set");
                        return;
                    }
                    builder.luminances = Some(super::Luminances {
                        min_lum_scaled: min_lum,
                        max_lum,
                        reference_lum,
                    });
                });
            }
            wp_image_description_creator_params_v1::Request::SetMasteringDisplayPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                with_builder(self, resource, |builder| {
                    if !is_feature_supported(
                        state.color_management_state(),
                        Feature::SetMasteringDisplayPrimaries,
                    ) {
                        resource.post_error(
                            Err::UnsupportedFeature,
                            "set_mastering_display_primaries is not supported",
                        );
                        return;
                    }
                    if builder.set_mastering_display_primaries(ChromaticityCoords {
                        red_x: r_x,
                        red_y: r_y,
                        green_x: g_x,
                        green_y: g_y,
                        blue_x: b_x,
                        blue_y: b_y,
                        white_x: w_x,
                        white_y: w_y,
                    }) {
                        resource.post_error(Err::AlreadySet, "mastering primaries already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::SetMasteringLuminance { min_lum, max_lum } => {
                with_builder(self, resource, |builder| {
                    if !is_feature_supported(
                        state.color_management_state(),
                        Feature::SetMasteringDisplayPrimaries,
                    ) {
                        resource.post_error(
                            Err::UnsupportedFeature,
                            "set_mastering_luminance is not supported",
                        );
                        return;
                    }
                    // Spec: min_lum is *10_000; max_lum is unscaled. max > min.
                    if (max_lum as u64) * 10_000 <= min_lum as u64 {
                        resource.post_error(Err::InvalidLuminance, "max <= min mastering luminance");
                        return;
                    }
                    if builder.set_mastering_luminance(min_lum, max_lum) {
                        resource.post_error(Err::AlreadySet, "mastering luminance already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::SetMaxCll { max_cll } => {
                with_builder(self, resource, |builder| {
                    if builder.set_max_cll(max_cll) {
                        resource.post_error(Err::AlreadySet, "max_cll already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::SetMaxFall { max_fall } => {
                with_builder(self, resource, |builder| {
                    if builder.set_max_fall(max_fall) {
                        resource.post_error(Err::AlreadySet, "max_fall already set");
                    }
                });
            }
            wp_image_description_creator_params_v1::Request::Create { image_description } => {
                let mut guard = self.lock().unwrap();
                let Some(builder) = guard.take() else {
                    return;
                };

                let parametric = match builder.build() {
                    Ok(p) => p,
                    Err(DescriptionError::IncompleteSet) => {
                        resource.post_error(Err::IncompleteSet, "required parameter missing");
                        return;
                    }
                    Err(DescriptionError::InvalidLuminance) => {
                        resource.post_error(Err::InvalidLuminance, "invalid luminance");
                        return;
                    }
                    Err(DescriptionError::InconsistentSet) => {
                        // No corresponding protocol error code - fall back to
                        // the `failed` event.
                        let failed = data_init.init(image_description, GlobalData);
                        failed.failed(
                            wp_image_description_v1::Cause::Unsupported,
                            "inconsistent parametric parameters".into(),
                        );
                        return;
                    }
                };

                let description = state
                    .color_management_state()
                    .inner
                    .lock()
                    .unwrap()
                    .intern(ImageDescriptionContents::Parametric(parametric));
                let id = description.id();
                let instance = data_init.init(
                    image_description,
                    ImageDescriptionUserData {
                        description,
                        allow_info: false,
                    },
                );
                send_ready(&instance, id);
            }
            _ => {}
        }
    }
}

fn with_builder<F>(
    data: &Mutex<Option<ImageDescriptionParametricBuilder>>,
    _resource: &WpImageDescriptionCreatorParamsV1,
    f: F,
) where
    F: FnOnce(&mut ImageDescriptionParametricBuilder),
{
    let mut guard = data.lock().unwrap();
    if let Some(builder) = guard.as_mut() {
        f(builder);
    }
}

fn is_feature_supported(state: &ColorManagementState, feature: Feature) -> bool {
    state.inner.lock().unwrap().supported_features.contains(&feature)
}

fn is_tf_supported(state: &ColorManagementState, tf: TransferFunction) -> bool {
    state.inner.lock().unwrap().supported_tf_named.contains(&tf)
}

fn is_primaries_supported(state: &ColorManagementState, primaries: Primaries) -> bool {
    state
        .inner
        .lock()
        .unwrap()
        .supported_primaries_named
        .contains(&primaries)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The default primary color volume luminances a named transfer function
/// implies, per the `wp_color_manager_v1.transfer_function` entries; the
/// generic fallback is the sRGB set from `set_luminances`.
fn default_luminances(tf: &TransferFunctionSelection) -> super::Luminances {
    let (min_scaled, max, reference) = match tf {
        TransferFunctionSelection::Named(TransferFunction::St2084Pq) => (50, 10_000, 203),
        TransferFunctionSelection::Named(TransferFunction::Hlg) => (50, 1_000, 203),
        TransferFunctionSelection::Named(TransferFunction::Bt1886) => (100, 100, 100),
        _ => (2_000, 80, 80),
    };
    super::Luminances {
        min_lum_scaled: min_scaled,
        max_lum: max,
        reference_lum: reference,
    }
}

pub(super) fn emit_description_info(info: &WpImageDescriptionInfoV1, description: &ImageDescription) {
    match description.contents() {
        ImageDescriptionContents::Parametric(p) => {
            // The spec's event list for parametric descriptions: `primaries`,
            // `luminances`, `target_primaries` and `target_luminance` are
            // mandatory; `primaries_named` rides along when the set has a
            // name, and unset optional metadata falls back to the primary
            // color volume itself.
            let coords = match p.primaries {
                PrimariesSelection::Named(name) => {
                    info.primaries_named(name);
                    super::render_primaries_from_named(name)
                        .as_ref()
                        .map(super::chromaticity_coords_from_render)
                }
                PrimariesSelection::Custom(c) => Some(c),
            };
            if let Some(c) = coords {
                info.primaries(
                    c.red_x, c.red_y, c.green_x, c.green_y, c.blue_x, c.blue_y, c.white_x, c.white_y,
                );
            }
            match p.transfer_function {
                TransferFunctionSelection::Named(name) => info.tf_named(name),
                TransferFunctionSelection::Power { eexp } => info.tf_power(eexp),
            }
            let lum = p
                .luminances
                .unwrap_or_else(|| default_luminances(&p.transfer_function));
            info.luminances(lum.min_lum_scaled, lum.max_lum, lum.reference_lum);
            if let Some(mdp) = p.mastering_display_primaries.as_ref().or(coords.as_ref()) {
                info.target_primaries(
                    mdp.red_x,
                    mdp.red_y,
                    mdp.green_x,
                    mdp.green_y,
                    mdp.blue_x,
                    mdp.blue_y,
                    mdp.white_x,
                    mdp.white_y,
                );
            }
            let (target_min, target_max) = p
                .mastering_luminance
                .unwrap_or((lum.min_lum_scaled, lum.max_lum));
            info.target_luminance(target_min, target_max);
            if let Some(cll) = p.max_cll {
                info.target_max_cll(cll);
            }
            if let Some(fall) = p.max_fall {
                info.target_max_fall(fall);
            }
        }
        ImageDescriptionContents::Icc { data } => {
            // Reachable: `ColorManagementState::build_icc` is public, and descriptions
            // installed on an output get `allow_info: true`. The spec requires
            // `icc_file`; emitting nothing but `done` is a protocol violation.
            match icc_file_fd(data) {
                Some((file, len)) => {
                    use std::os::fd::AsFd;
                    info.icc_file(file.as_fd(), len)
                }
                None => error!("ImageDescriptionInfo: could not expose ICC profile as an fd"),
            }
        }
        ImageDescriptionContents::WindowsScrgb => {
            error!("ImageDescriptionInfo: Windows-scRGB info emission not implemented");
        }
    }
}

fn read_icc_file(fd: std::os::fd::OwnedFd, offset: u32, length: u32) -> Result<Vec<u8>, std::io::Error> {
    use std::io::{Read, Seek, SeekFrom};

    let file = std::fs::File::from(fd);

    // The fd comes straight from the client, and this read happens on the
    // compositor's event-loop thread. Refuse anything that is not a regular
    // file whose size covers the requested window: pipes, sockets, and
    // char devices can block `read` indefinitely, freezing the whole
    // compositor. (A hostile userspace filesystem can still stall a regular
    // file — fully defending against that needs the read moved off-thread —
    // but this closes off every fd type that blocks by design.)
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ICC profile fd is not a regular file",
        ));
    }
    let end = offset as u64 + length as u64;
    if metadata.len() < end {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "ICC profile fd is smaller than offset + length",
        ));
    }

    let mut file = file;
    file.seek(SeekFrom::Start(offset as u64))?;
    let mut buf = vec![0u8; length as usize];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Materialise ICC bytes as a file descriptor for `wp_image_description_info_v1.icc_file`.
///
/// The client mmaps this MAP_PRIVATE, so a plain temp file is sufficient; it is unlinked
/// immediately and only the fd is handed over.
fn icc_file_fd(data: &[u8]) -> Option<(std::fs::File, u32)> {
    use std::io::{Seek, SeekFrom, Write};

    let len = u32::try_from(data.len()).ok()?;
    let mut file = tempfile::tempfile().ok()?;
    file.write_all(data).ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;
    Some((file, len))
}

/// Send `ready`, using the version-2 form when the client bound it.
///
/// Version 1 carries the id as a u32 and version 2 widens it to u64. Selecting on the
/// resource's own version keeps both correct, so binding v2 later needs no changes here.
pub(super) fn send_ready(resource: &WpImageDescriptionV1, id: u64) {
    if resource.version() >= 2 {
        // The wire splits the 64-bit id into two u32s rather than carrying a u64.
        resource.ready2((id >> 32) as u32, id as u32);
    } else {
        resource.ready(id as u32);
    }
}

/// Send `preferred_changed`, using the version-2 form when the client bound it.
pub(super) fn send_preferred_changed(resource: &WpColorManagementSurfaceFeedbackV1, id: u64) {
    if resource.version() >= 2 {
        resource.preferred_changed2((id >> 32) as u32, id as u32);
    } else {
        resource.preferred_changed(id as u32);
    }
}
