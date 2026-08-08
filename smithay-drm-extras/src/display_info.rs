//! # EDID - Extended Display Identification Data
//!
//! This module is meant to help with extraction of EDID data from connectors
//!
//! ```no_run
//! # mod helpers { include!("./docs/doctest_helpers.rs"); };
//! # let drm_device: helpers::FakeDevice = todo!();
//! # let connector = todo!();
//! use smithay_drm_extras::display_info;
//!
//! let info = display_info::for_connector(&drm_device, connector).unwrap();
//!
//! println!("Monitor name: {:?}", info.model());
//! println!("Manufacturer name: {:?}", info.make());
//! ```

use drm::control::{Device as ControlDevice, connector};
use libdisplay_info::info::Info;

/// Try to read the [`Info`] from the connector EDID property
pub fn for_connector(device: &impl ControlDevice, connector: connector::Handle) -> Option<Info> {
    let props = device.get_properties(connector).ok()?;

    let (info, value) = props
        .into_iter()
        .filter_map(|(handle, value)| {
            let info = device.get_property(handle).ok()?;

            Some((info, value))
        })
        .find(|(info, _)| info.name().to_str() == Ok("EDID"))?;

    let blob = info.value_type().convert_value(value).as_blob()?;
    let data = device.get_property_blob(blob).ok()?;

    Info::parse_edid(&data).ok()
}

/// What a sink reports it can do with HDR, read from its EDID.
///
/// From the CTA-861 HDR Static Metadata Data Block and Colorimetry Data Block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrCapability {
    /// Sink accepts the SMPTE ST 2084 (PQ) EOTF.
    pub pq: bool,
    /// Sink accepts the Hybrid Log-Gamma EOTF.
    pub hlg: bool,
    /// Sink accepts a BT.2020 RGB signal colorimetry.
    pub bt2020_rgb: bool,
    /// Desired content luminance range in cd/m², as `(min, max)`, when advertised.
    pub luminance: Option<(f32, f32)>,
}

impl HdrCapability {
    /// Whether the sink can be driven as HDR10: PQ plus BT.2020 RGB.
    pub fn supports_hdr10(&self) -> bool {
        self.pq && self.bt2020_rgb
    }
}

/// Read the sink's HDR capability from its EDID.
///
/// Returns `None` when the connector exposes no usable EDID. Note this goes through the DRM
/// connector property rather than `/sys/class/drm/*/edid`, which the NVIDIA driver never
/// populates.
pub fn hdr_capability(
    device: &impl ControlDevice,
    connector: connector::Handle,
) -> Option<HdrCapability> {
    let info = for_connector(device, connector)?;
    Some(hdr_capability_from_info(&info))
}

/// [`HdrCapability`] from an already-parsed [`Info`].
pub fn hdr_capability_from_info(info: &Info) -> HdrCapability {
    let hdr = info.hdr_static_metadata();
    let colorimetry = info.supported_signal_colorimetry();

    // A zero max is "not advertised" rather than a real limit.
    let luminance = (hdr.desired_content_max_luminance > 0.0)
        .then_some((hdr.desired_content_min_luminance, hdr.desired_content_max_luminance));

    HdrCapability {
        pq: hdr.pq,
        hlg: hdr.hlg,
        bt2020_rgb: colorimetry.bt2020_rgb,
        luminance,
    }
}
