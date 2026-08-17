use std::sync::Arc;

use wayland_protocols::wp::color_management::v1::server::wp_color_manager_v1::{Primaries, TransferFunction};

use super::{
    DescriptionError, ImageDescriptionContents, ImageDescriptionIccBuilder,
    ImageDescriptionParametricBuilder, Luminances, PrimariesSelection, TransferFunctionSelection,
    next_description_id, parametric_from_render_description, render_description_from_contents,
};

#[test]
fn parametric_builder_rejects_missing_required_fields() {
    assert_eq!(
        ImageDescriptionParametricBuilder::default().build().unwrap_err(),
        DescriptionError::IncompleteSet
    );

    let mut b = ImageDescriptionParametricBuilder::default();
    b.set_transfer_function(TransferFunctionSelection::Named(TransferFunction::Gamma22));
    assert_eq!(b.build().unwrap_err(), DescriptionError::IncompleteSet);

    let mut b = ImageDescriptionParametricBuilder::default();
    b.set_primaries(PrimariesSelection::Named(Primaries::Srgb));
    assert_eq!(b.build().unwrap_err(), DescriptionError::IncompleteSet);
}

#[test]
fn parametric_builder_set_twice_signals() {
    let mut b = ImageDescriptionParametricBuilder::default();
    assert!(!b.set_transfer_function(TransferFunctionSelection::Named(TransferFunction::Gamma22)));
    assert!(b.set_transfer_function(TransferFunctionSelection::Named(TransferFunction::St2084Pq)));

    let mut b = ImageDescriptionParametricBuilder::default();
    assert!(!b.set_primaries(PrimariesSelection::Named(Primaries::Srgb)));
    assert!(b.set_primaries(PrimariesSelection::Named(Primaries::Bt2020)));

    let mut b = ImageDescriptionParametricBuilder::default();
    assert!(!b.set_max_cll(1000));
    assert!(b.set_max_cll(2000));

    let mut b = ImageDescriptionParametricBuilder::default();
    assert!(!b.set_max_fall(500));
    assert!(b.set_max_fall(600));
}

#[test]
fn parametric_builder_happy_path() {
    let mut b = ImageDescriptionParametricBuilder::default();
    b.set_primaries(PrimariesSelection::Named(Primaries::Bt2020));
    b.set_transfer_function(TransferFunctionSelection::Named(TransferFunction::St2084Pq));
    b.set_max_cll(1000);
    b.set_max_fall(400);
    let description = b.build().unwrap();
    assert!(matches!(
        description.primaries,
        PrimariesSelection::Named(Primaries::Bt2020)
    ));
    assert!(matches!(
        description.transfer_function,
        TransferFunctionSelection::Named(TransferFunction::St2084Pq)
    ));
    assert_eq!(description.max_cll, Some(1000));
    assert_eq!(description.max_fall, Some(400));
}

#[test]
fn parametric_builder_rejects_fall_greater_than_cll() {
    let mut b = ImageDescriptionParametricBuilder::default();
    b.set_primaries(PrimariesSelection::Named(Primaries::Bt2020));
    b.set_transfer_function(TransferFunctionSelection::Named(TransferFunction::St2084Pq));
    b.set_max_cll(400);
    b.set_max_fall(1000);
    assert_eq!(b.build().unwrap_err(), DescriptionError::InvalidLuminance);
}

#[test]
fn parametric_builder_carries_luminances_and_mastering() {
    let mut b = ImageDescriptionParametricBuilder::default();
    b.set_primaries(PrimariesSelection::Named(Primaries::Bt2020));
    b.set_transfer_function(TransferFunctionSelection::Named(TransferFunction::St2084Pq));
    b.luminances = Some(Luminances {
        min_lum_scaled: 5,
        max_lum: 10000,
        reference_lum: 203,
    });
    b.set_mastering_luminance(100, 10000);
    let p = b.build().unwrap();
    assert_eq!(p.luminances.as_ref().unwrap().reference_lum, 203);
    assert_eq!(p.mastering_luminance, Some((100, 10000)));
}

#[test]
fn icc_builder_rejects_empty() {
    assert_eq!(
        ImageDescriptionIccBuilder::default().build().unwrap_err(),
        DescriptionError::IncompleteSet
    );
}

#[test]
fn icc_builder_happy_path() {
    let mut b = ImageDescriptionIccBuilder::default();
    assert!(!b.set_data(vec![0x41, 0x42, 0x43]));
    assert!(b.set_data(vec![0x44, 0x45, 0x46]));
    let contents = b.build().unwrap();
    match contents {
        ImageDescriptionContents::Icc { data } => assert_eq!(&*data, &[0x44, 0x45, 0x46]),
        _ => panic!("expected ICC contents"),
    }
}

#[test]
fn description_ids_are_unique_and_monotonic() {
    let a = next_description_id();
    let b = next_description_id();
    let c = next_description_id();
    assert!(a < b && b < c);
}

#[test]
fn parametric_contents_equal_on_identical_params() {
    let build = || {
        let mut b = ImageDescriptionParametricBuilder::default();
        b.set_primaries(PrimariesSelection::Named(Primaries::Bt2020));
        b.set_transfer_function(TransferFunctionSelection::Named(TransferFunction::St2084Pq));
        b.set_mastering_luminance(50, 4000);
        ImageDescriptionContents::Parametric(b.build().unwrap())
    };
    assert_eq!(build(), build());
}

#[test]
fn icc_contents_equal_on_identical_bytes() {
    let bytes: Arc<[u8]> = Arc::from(vec![1, 2, 3, 4].into_boxed_slice());
    let a = ImageDescriptionContents::Icc { data: bytes.clone() };
    let b = ImageDescriptionContents::Icc { data: bytes };
    assert_eq!(a, b);
}

#[test]
fn render_description_round_trips_named_values() {
    let render = crate::utils::color::ImageDescription {
        primaries: crate::utils::color::Primaries::DCI_P3,
        transfer_function: crate::utils::color::TransferFunction::Bt1886,
        ..crate::utils::color::ImageDescription::HDR10
    };

    let contents = ImageDescriptionContents::Parametric(parametric_from_render_description(&render));
    assert_eq!(render_description_from_contents(&contents), Some(render));
}

#[test]
fn render_description_round_trips_custom_values() {
    let render = crate::utils::color::ImageDescription {
        primaries: crate::utils::color::Primaries {
            red: (0.700_000, 0.200_000),
            green: (0.150_000, 0.750_000),
            blue: (0.100_000, 0.050_000),
            white: (0.312_700, 0.329_000),
        },
        transfer_function: crate::utils::color::TransferFunction::Power(2.4),
        luminance: Some(crate::utils::color::Luminance {
            min: 0.0500,
            max: 300.0,
            reference: 120.0,
        }),
        mastering_display: Some(crate::utils::color::MasteringDisplay {
            primaries: crate::utils::color::Primaries::BT2020,
            luminance: crate::utils::color::Luminance {
                min: 0.0050,
                max: 1000.0,
                reference: 1000.0,
            },
        }),
        max_cll: Some(800.0),
        max_fall: Some(300.0),
    };

    let contents = ImageDescriptionContents::Parametric(parametric_from_render_description(&render));
    assert_eq!(render_description_from_contents(&contents), Some(render));
}

// ---------------------------------------------------------------------------
// Background ICC reader
// ---------------------------------------------------------------------------

#[test]
fn icc_reader_round_trips_bytes_at_offset() {
    use std::io::{Seek, SeekFrom, Write};

    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"HEADmocked-icc-profile-bytesTAIL").unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();

    let bytes = super::read_icc_from_fd(file, 4, 24).expect("read should succeed");
    assert_eq!(&bytes, b"mocked-icc-profile-bytes");
}

#[test]
fn icc_reader_rejects_short_files() {
    use std::io::Write;

    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"too short").unwrap();

    // Requested window extends past EOF: the spec's out_of_file case.
    assert!(matches!(
        super::read_icc_from_fd(file.try_clone().unwrap(), 0, 100),
        Err(super::IccReadError::OutOfFile)
    ));
    assert!(matches!(
        super::read_icc_from_fd(file, 8, 2),
        Err(super::IccReadError::OutOfFile)
    ));
}

#[test]
fn icc_reader_rejects_non_regular_files() {
    // A pipe read end: not a regular file, and reading it could block forever.
    let (read_end, _write_end) = std::io::pipe().unwrap();
    let file = std::fs::File::from(std::os::fd::OwnedFd::from(read_end));
    assert!(matches!(
        super::read_icc_from_fd(file, 0, 16),
        Err(super::IccReadError::NotRegularFile)
    ));
}

#[test]
fn icc_builder_source_states() {
    // Inline data still builds synchronously.
    let mut b = ImageDescriptionIccBuilder::default();
    assert!(!b.is_set());
    assert!(!b.set_data(vec![1, 2, 3]));
    assert!(b.is_set());
    assert!(b.set_data(vec![4]));
    assert!(matches!(
        b.build(),
        Ok(ImageDescriptionContents::Icc { .. })
    ));

    // An empty builder reports the incomplete set.
    assert_eq!(
        ImageDescriptionIccBuilder::default().build().unwrap_err(),
        DescriptionError::IncompleteSet
    );
}
