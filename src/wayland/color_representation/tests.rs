use wayland_protocols::wp::color_representation::v1::server::wp_color_representation_surface_v1::{
    AlphaMode, ChromaLocation, Coefficients, Range,
};

use super::ColorRepresentationSurfaceCachedState;

#[test]
fn cached_state_defaults_are_unset() {
    let state = ColorRepresentationSurfaceCachedState::default();
    assert!(state.alpha_mode().is_none());
    assert!(state.coefficients_and_range().is_none());
    assert!(state.chroma_location().is_none());
}

#[test]
fn cached_state_round_trips_fields() {
    let mut state = ColorRepresentationSurfaceCachedState::default();
    state.alpha_mode = Some(AlphaMode::Straight);
    state.coefficients_and_range = Some((Coefficients::Bt709, Range::Limited));
    state.chroma_location = Some(ChromaLocation::Type0);

    assert_eq!(state.alpha_mode(), Some(AlphaMode::Straight));
    assert_eq!(
        state.coefficients_and_range(),
        Some((Coefficients::Bt709, Range::Limited))
    );
    assert_eq!(state.chroma_location(), Some(ChromaLocation::Type0));
}
