//! Control channel and pixel-verification engine for the on-hardware HDR
//! test suite.
//!
//! `anvil/scripts/hdr-suite.sh` runs anvil from a bare VT with
//! `ANVIL_HDR_CI_FIFO=<path>` set and drives it through a FIFO with one-line
//! commands:
//!
//! ```text
//! hdr on | hdr off          switch the outputs between HDR and SDR
//! profile <name>            drive the outputs with a specific monitor
//!                           profile: srgb, hdr10, hdr10-1000, hdr-p3
//! pattern <key>             select a test pattern (see hdr_pattern::Pattern::key)
//! transform <name>          set the output transform: normal, 90, 180, 270,
//!                           flipped, flipped-90, flipped-180, flipped-270
//! scale <factor>            set the output scale (0.25 ..= 4.0)
//! verify                    run the pixel checks and log the results
//! quit                      shut anvil down cleanly
//! ```
//!
//! `verify` renders a battery of test elements offscreen **through the real
//! renderer** (same GPU, driver, and shader pipeline that feeds scanout) at
//! the output's current mode, transform, and image description, reads the
//! framebuffer back, and compares patch colors against CPU-computed
//! expectations from [`Color32F::convert_color_space`]. Results are logged as
//! single `HDRCI check=…` lines the suite script parses:
//!
//! - `solid-<color>`: an sRGB solid converted by the pipeline must match the
//!   CPU conversion into the output space.
//! - `raw-<color>`: a patch carrying the output's own description must be
//!   written verbatim (identity conversion).
//! - `texture-<color>`: the same colors uploaded as a texture and drawn
//!   through the GLES shader conversion path.
//! - `clear`: the damage-tracker clear color must be converted too.
//! - `corner-<corner>`: orientation markers must land on the framebuffer
//!   corners the current output transform maps them to.

use std::io::BufRead;
use std::path::PathBuf;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Color32F, ExportMem, ImportMem, Offscreen, Renderer, TextureMapping,
            damage::OutputDamageTracker,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::{SolidColorBuffer, SolidColorRenderElement},
            },
            gles::GlesTexture,
        },
    },
    render_elements,
    reexports::calloop::channel::Sender,
    utils::{
        Buffer, Logical, Physical, Point, Rectangle, Size, Transform,
        color::{ImageDescription, Luminance, Primaries, TransferFunction},
    },
};
use tracing::{info, warn};

/// A command received over the control FIFO.
#[derive(Debug, Clone)]
pub enum CiCommand {
    /// Force HDR on or off, like the Super+H toggle.
    Hdr(bool),
    /// Drive the outputs with a named monitor profile (see
    /// [`profile_description`]).
    Profile(String),
    /// Select a test pattern by [`crate::hdr_pattern::Pattern::key`].
    Pattern(String),
    /// Apply an output transform to every output.
    Transform(Transform),
    /// Apply an output scale to every output.
    Scale(f64),
    /// Run the pixel verification battery and log the results.
    Verify,
    /// Shut the compositor down.
    Quit,
}

/// Parse one FIFO line. Empty lines and `#` comments yield `None`.
pub fn parse_command(line: &str) -> Option<CiCommand> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut words = line.split_whitespace();
    let verb = words.next()?;
    match (verb, words.next()) {
        ("hdr", Some("on")) => Some(CiCommand::Hdr(true)),
        ("hdr", Some("off")) => Some(CiCommand::Hdr(false)),
        ("profile", Some(name)) => Some(CiCommand::Profile(name.to_string())),
        ("pattern", Some(key)) => Some(CiCommand::Pattern(key.to_string())),
        ("transform", Some(name)) => parse_transform(name).map(CiCommand::Transform),
        ("scale", Some(factor)) => match factor.parse::<f64>() {
            Ok(factor) if (0.25..=4.0).contains(&factor) => Some(CiCommand::Scale(factor)),
            _ => {
                warn!("HDRCI invalid scale: {factor:?}");
                None
            }
        },
        ("verify", None) => Some(CiCommand::Verify),
        ("quit", None) => Some(CiCommand::Quit),
        _ => {
            warn!("HDRCI unknown command: {line:?}");
            None
        }
    }
}

/// Resolve a monitor-profile name to the output image description to drive
/// the outputs with (`None` inside = SDR / connector defaults).
///
/// Returns `None` for unknown names.
pub fn profile_description(name: &str) -> Option<Option<ImageDescription>> {
    Some(match name {
        // SDR: no description, connector returns to its defaults.
        "srgb" | "sdr" => None,
        // Reference HDR10 (BT.2020 + PQ, 0.005..10000 cd/m², 203 reference).
        "hdr10" => Some(ImageDescription::HDR10),
        // A typical consumer panel profile: same encoding, 1000 cd/m² peak.
        // Exercises different HDR_OUTPUT_METADATA without changing the matrix.
        "hdr10-1000" => Some(ImageDescription {
            luminance: Some(Luminance {
                min: 0.005,
                max: 1_000.0,
                reference: 203.0,
            }),
            ..ImageDescription::HDR10
        }),
        // Display-P3 primaries with PQ: a different primary conversion matrix
        // and a different connector `Colorspace` value than BT.2020. Drivers
        // that reject it exercise the clean SDR fallback path instead.
        "hdr-p3" => Some(ImageDescription {
            primaries: Primaries::DISPLAY_P3,
            transfer_function: TransferFunction::St2084Pq,
            luminance: Some(Luminance::HDR10),
            mastering_display: None,
            max_cll: None,
            max_fall: None,
        }),
        _ => return None,
    })
}

fn parse_transform(name: &str) -> Option<Transform> {
    Some(match name {
        "normal" => Transform::Normal,
        "90" => Transform::_90,
        "180" => Transform::_180,
        "270" => Transform::_270,
        "flipped" => Transform::Flipped,
        "flipped-90" => Transform::Flipped90,
        "flipped-180" => Transform::Flipped180,
        "flipped-270" => Transform::Flipped270,
        _ => {
            warn!("HDRCI unknown transform: {name:?}");
            return None;
        }
    })
}

/// Read commands from the FIFO at `path` on a background thread, forwarding
/// them to `sender` (a calloop channel, so the event loop wakes per command).
///
/// The FIFO is created if missing. Opening a FIFO for reading blocks until a
/// writer appears, and reading returns EOF whenever the writer closes — the
/// loop simply reopens for the next command batch.
pub fn spawn_fifo_reader(path: PathBuf, sender: Sender<CiCommand>) {
    if !path.exists() {
        use smithay::reexports::rustix::fs::{self, FileType, Mode};
        if let Err(err) = fs::mknodat(
            fs::CWD,
            &path,
            FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        ) {
            warn!("HDRCI failed to create control fifo {}: {err}", path.display());
        }
    }

    std::thread::Builder::new()
        .name("anvil-hdr-ci".into())
        .spawn(move || {
            loop {
                let file = match std::fs::File::open(&path) {
                    Ok(file) => file,
                    Err(err) => {
                        warn!("HDRCI failed to open control fifo {}: {err}", path.display());
                        return;
                    }
                };
                for line in std::io::BufReader::new(file).lines() {
                    let Ok(line) = line else { break };
                    if let Some(command) = parse_command(&line) {
                        let quit = matches!(command, CiCommand::Quit);
                        if sender.send(command).is_err() || quit {
                            return;
                        }
                    }
                }
                // Writer closed the FIFO; block on open() again for the next
                // batch of commands.
            }
        })
        .expect("failed to spawn the HDR CI fifo reader");
}

// ---------------------------------------------------------------------------
// Pixel verification
// ---------------------------------------------------------------------------

render_elements! {
    /// Elements the verification battery renders.
    pub CiRenderElement<R> where R: ImportMem;
    Solid=SolidColorRenderElement,
    Texture=MemoryRenderBufferRenderElement<R>,
}

/// Result of one verification check.
#[derive(Debug)]
pub struct CheckReport {
    /// Check identifier, e.g. `solid-white` or `corner-top-left`.
    pub name: String,
    /// Whether the sampled color matched the expectation.
    pub pass: bool,
}

/// Maximum per-channel deviation between the sampled and the expected color.
///
/// The framebuffer is read back at 8 bits per channel and the GPU runs the
/// conversion in a different order and precision than the CPU reference, so a
/// few code values of slack are needed; a wrong matrix, transfer function, or
/// luminance scale is off by far more than this.
const TOLERANCE: f32 = 6.0 / 255.0;

struct Check {
    name: String,
    /// Patch rectangle in element (pre-transform, output logical/physical)
    /// space.
    rect: Rectangle<i32, Physical>,
    /// Expected color, already encoded for the output.
    expected: Color32F,
}

/// Render the verification battery offscreen and compare the readback against
/// CPU expectations. Every check is logged as a single `HDRCI check=…` line;
/// the returned reports allow the caller to aggregate.
#[allow(clippy::too_many_arguments)]
pub fn run_verification<R>(
    renderer: &mut R,
    fb_size: Size<i32, Physical>,
    scale: f64,
    transform: Transform,
    output_description: ImageDescription,
    clear_color: Color32F,
    label: &str,
) -> Result<Vec<CheckReport>, String>
where
    R: Renderer + ImportMem + ExportMem + Offscreen<GlesTexture>,
    R::TextureId: Clone + Send + 'static,
{
    let convert = |srgb: [f32; 4]| {
        Color32F::from(srgb).convert_color_space(ImageDescription::SRGB, output_description)
    };

    // The battery is laid out in *logical* coordinates and converted to
    // physical positions through the same production helpers the compositor
    // uses (`to_physical_precise_round`), so output scaling is part of what is
    // under test. Element space (physical) is the output size with the
    // transform applied — 90°/270° swap width and height.
    let space = transform.transform_size(fb_size);
    let logical: Size<i32, Logical> = space.to_f64().to_logical(scale).to_i32_round();
    let (w, h) = (logical.w, logical.h);
    if w < 220 || h < 220 {
        return Err(format!("output too small for verification: {w}x{h} logical"));
    }

    let to_phys = |rect: Rectangle<i32, Logical>| -> Rectangle<i32, Physical> {
        Rectangle::new(
            rect.loc.to_physical_precise_round(scale),
            rect.size.to_physical_precise_round(scale),
        )
    };

    let mut elements: Vec<CiRenderElement<R>> = Vec::new();
    let mut checks: Vec<Check> = Vec::new();

    let solid = |elements: &mut Vec<CiRenderElement<R>>,
                 rect: Rectangle<i32, Logical>,
                 color: Color32F,
                 description: ImageDescription| {
        let buffer = SolidColorBuffer::new(rect.size, color);
        elements.push(
            SolidColorRenderElement::from_buffer_with_description(
                &buffer,
                rect.loc.to_physical_precise_round(scale),
                scale,
                1.0,
                Kind::Unspecified,
                description,
            )
            .into(),
        );
    };

    // Corner markers: written verbatim (output description) so the sampled
    // value equals the marker color exactly; only their *position* is under
    // test. Sized 1/8th of the shorter edge.
    let marker = (w.min(h) / 8).max(24);
    for (corner, srgb) in crate::hdr_pattern::ORIENTATION_CORNERS {
        let (x, y) = match *corner {
            "top-left" => (0, 0),
            "top-right" => (w - marker, 0),
            "bottom-left" => (0, h - marker),
            _ => (w - marker, h - marker),
        };
        let rect = Rectangle::<i32, Logical>::new((x, y).into(), (marker, marker).into());
        solid(&mut elements, rect, Color32F::from(*srgb), output_description);
        checks.push(Check {
            name: format!("corner-{corner}"),
            rect: to_phys(rect),
            expected: Color32F::from(*srgb),
        });
    }

    // Four horizontal bands between the corner markers.
    let x0 = marker + 8;
    let content_w = w - 2 * x0;
    let y0 = marker + 8;
    let band_h = (h - 2 * y0) / 4;
    let colors = crate::hdr_pattern::CHECK_COLORS;
    let n = colors.len() as i32;
    let patch_w = content_w / n;
    let band = |index: i32| y0 + index * band_h;

    // Band 0: sRGB solids the pipeline must convert.
    // Band 1: pre-converted references the pipeline must pass through.
    for (i, (name, srgb)) in colors.iter().enumerate() {
        let expected = convert(*srgb);
        let converted_rect =
            Rectangle::<i32, Logical>::new((x0 + i as i32 * patch_w, band(0)).into(), (patch_w, band_h).into());
        solid(&mut elements, converted_rect, Color32F::from(*srgb), ImageDescription::SRGB);
        checks.push(Check {
            name: format!("solid-{name}"),
            rect: to_phys(converted_rect),
            expected,
        });

        let raw_rect =
            Rectangle::<i32, Logical>::new((x0 + i as i32 * patch_w, band(1)).into(), (patch_w, band_h).into());
        solid(&mut elements, raw_rect, expected, output_description);
        checks.push(Check {
            name: format!("raw-{name}"),
            rect: to_phys(raw_rect),
            expected,
        });
    }

    // Band 2: the same colors as one texture, drawn through the GLES shader
    // conversion path (texture metadata defaults to sRGB).
    const TEX_PATCH: i32 = 16;
    let mut pixels = Vec::with_capacity((n * TEX_PATCH * TEX_PATCH * 4) as usize);
    for _row in 0..TEX_PATCH {
        for (_, srgb) in colors.iter() {
            let px = srgb.map(|c| (c * 255.0).round() as u8);
            for _col in 0..TEX_PATCH {
                pixels.extend_from_slice(&px);
            }
        }
    }
    let tex_buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Abgr8888,
        (n * TEX_PATCH, TEX_PATCH),
        1,
        Transform::Normal,
        None,
    );
    let tex_rect = Rectangle::<i32, Logical>::new((x0, band(2)).into(), (patch_w * n, band_h).into());
    let tex_loc: Point<i32, Physical> = tex_rect.loc.to_physical_precise_round(scale);
    let tex_element = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        tex_loc.to_f64(),
        &tex_buffer,
        None,
        None,
        Some(tex_rect.size),
        Kind::Unspecified,
    )
    .map_err(|err| format!("failed to import the texture strip: {err:?}"))?;
    elements.push(tex_element.into());
    for (i, (name, srgb)) in colors.iter().enumerate() {
        checks.push(Check {
            name: format!("texture-{name}"),
            rect: to_phys(Rectangle::new(
                (x0 + i as i32 * patch_w, band(2)).into(),
                (patch_w, band_h).into(),
            )),
            expected: convert(*srgb),
        });
    }

    // Band 3: left empty — the clear color, converted by the damage tracker.
    checks.push(Check {
        name: "clear".into(),
        rect: to_phys(Rectangle::new((x0, band(3)).into(), (content_w, band_h).into())),
        expected: clear_color.convert_color_space(ImageDescription::SRGB, output_description),
    });

    // Render the battery offscreen at the output's real size and transform.
    let buffer_size = Size::<i32, Buffer>::from((fb_size.w, fb_size.h));
    let mut offscreen: GlesTexture = renderer
        .create_buffer(Fourcc::Abgr8888, buffer_size)
        .map_err(|err| format!("failed to create the offscreen buffer: {err:?}"))?;
    let mut framebuffer = renderer
        .bind(&mut offscreen)
        .map_err(|err| format!("failed to bind the offscreen buffer: {err:?}"))?;

    let mut damage_tracker = OutputDamageTracker::new(fb_size, scale, transform);
    damage_tracker.set_output_image_description(Some(output_description));
    let render_result = damage_tracker
        .render_output(renderer, &mut framebuffer, 0, &elements, clear_color)
        .map_err(|err| format!("failed to render the verification battery: {err:?}"))?;
    render_result.sync.wait().map_err(|_| "render sync interrupted".to_string())?;

    let region = Rectangle::<i32, Buffer>::from_size(buffer_size);
    let mapping = renderer
        .copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)
        .map_err(|err| format!("failed to copy the framebuffer: {err:?}"))?;
    drop(framebuffer);
    let flipped = mapping.flipped();
    let data = renderer
        .map_texture(&mapping)
        .map_err(|err| format!("failed to map the readback: {err:?}"))?;

    // Sample the readback and judge every check.
    let sample = |rect: Rectangle<i32, Physical>| -> [f32; 3] {
        // Element space -> framebuffer space, the same mapping direct scanout
        // uses for plane coordinates.
        let fb_rect = transform.invert().transform_rect_in(rect, &space);
        // Average the central region, staying away from patch edges.
        let inset_x = fb_rect.size.w / 4;
        let inset_y = fb_rect.size.h / 4;
        let x_range = (fb_rect.loc.x + inset_x)..(fb_rect.loc.x + fb_rect.size.w - inset_x).max(fb_rect.loc.x + inset_x + 1);
        let y_range = (fb_rect.loc.y + inset_y)..(fb_rect.loc.y + fb_rect.size.h - inset_y).max(fb_rect.loc.y + inset_y + 1);
        let mut acc = [0f64; 3];
        let mut count = 0f64;
        for y in y_range.clone().step_by(4) {
            let row = if flipped { fb_size.h - 1 - y } else { y };
            if row < 0 || row >= fb_size.h {
                continue;
            }
            for x in x_range.clone().step_by(4) {
                if x < 0 || x >= fb_size.w {
                    continue;
                }
                let offset = ((row * fb_size.w + x) * 4) as usize;
                if offset + 3 <= data.len() {
                    acc[0] += data[offset] as f64;
                    acc[1] += data[offset + 1] as f64;
                    acc[2] += data[offset + 2] as f64;
                    count += 1.0;
                }
            }
        }
        if count == 0.0 {
            return [-1.0; 3];
        }
        [
            (acc[0] / count / 255.0) as f32,
            (acc[1] / count / 255.0) as f32,
            (acc[2] / count / 255.0) as f32,
        ]
    };

    let mut reports = Vec::with_capacity(checks.len());
    for check in &checks {
        let got = sample(check.rect);
        let want = [check.expected.r(), check.expected.g(), check.expected.b()];
        let pass = got
            .iter()
            .zip(want.iter())
            .all(|(g, w)| (g - w).abs() <= TOLERANCE);
        info!(
            "HDRCI check={} label={} transform={:?} scale={scale} result={} got=[{:.4},{:.4},{:.4}] want=[{:.4},{:.4},{:.4}]",
            check.name,
            label,
            transform,
            if pass { "PASS" } else { "FAIL" },
            got[0],
            got[1],
            got[2],
            want[0],
            want[1],
            want[2],
        );
        reports.push(CheckReport {
            name: check.name.clone(),
            pass,
        });
    }

    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse() {
        assert!(matches!(parse_command("hdr on"), Some(CiCommand::Hdr(true))));
        assert!(matches!(parse_command("hdr off"), Some(CiCommand::Hdr(false))));
        assert!(matches!(parse_command("verify"), Some(CiCommand::Verify)));
        assert!(matches!(parse_command("quit"), Some(CiCommand::Quit)));
        assert!(matches!(
            parse_command("pattern conversion-check"),
            Some(CiCommand::Pattern(key)) if key == "conversion-check"
        ));
        assert!(matches!(
            parse_command("transform flipped-270"),
            Some(CiCommand::Transform(Transform::Flipped270))
        ));
        assert!(matches!(
            parse_command("scale 1.5"),
            Some(CiCommand::Scale(f)) if (f - 1.5).abs() < f64::EPSILON
        ));
        assert!(matches!(
            parse_command("profile hdr10-1000"),
            Some(CiCommand::Profile(name)) if name == "hdr10-1000"
        ));
        assert!(parse_command("").is_none());
        assert!(parse_command("# comment").is_none());
        assert!(parse_command("bogus").is_none());
        assert!(parse_command("transform 45").is_none());
        assert!(parse_command("scale 100").is_none());
    }

    #[test]
    fn profiles_resolve() {
        assert!(matches!(profile_description("srgb"), Some(None)));
        assert!(matches!(profile_description("sdr"), Some(None)));
        assert_eq!(
            profile_description("hdr10"),
            Some(Some(ImageDescription::HDR10))
        );
        let hdr1000 = profile_description("hdr10-1000").unwrap().unwrap();
        assert_eq!(hdr1000.luminance.unwrap().max, 1_000.0);
        assert_eq!(hdr1000.primaries, ImageDescription::HDR10.primaries);
        let p3 = profile_description("hdr-p3").unwrap().unwrap();
        assert_eq!(p3.primaries, Primaries::DISPLAY_P3);
        assert_eq!(p3.transfer_function, TransferFunction::St2084Pq);
        assert!(profile_description("bogus").is_none());
    }

    #[test]
    fn corner_mapping_matches_the_scanout_convention() {
        // The sampler maps element-space rects to framebuffer coordinates with
        // the exact expression the DRM compositor uses for plane destination
        // rects. Pin the unambiguous cases so a convention change is caught in
        // CI rather than on hardware.
        let fb: Size<i32, Physical> = (1920, 1080).into();

        // Normal: identity.
        let space = Transform::Normal.transform_size(fb);
        let rect = Rectangle::<i32, Physical>::new((0, 0).into(), (100, 100).into());
        assert_eq!(Transform::Normal.invert().transform_rect_in(rect, &space), rect);

        // 180°: the top-left marker lands at the bottom-right of the framebuffer.
        let space = Transform::_180.transform_size(fb);
        let mapped = Transform::_180.invert().transform_rect_in(rect, &space);
        assert_eq!(mapped.loc, (1820, 980).into());

        // 90°/270°: element space is portrait (1080x1920) and the marker ends
        // up in one of the two adjacent framebuffer corners.
        for transform in [Transform::_90, Transform::_270] {
            let space = transform.transform_size(fb);
            let mapped = transform.invert().transform_rect_in(rect, &space);
            let corners = [(0, 0), (1820, 0), (0, 980), (1820, 980)];
            assert!(
                corners.contains(&(mapped.loc.x, mapped.loc.y)),
                "{transform:?} mapped the corner marker to {:?}",
                mapped.loc
            );
            assert_ne!((mapped.loc.x, mapped.loc.y), (0, 0), "{transform:?} left the corner in place");
        }
    }
}
