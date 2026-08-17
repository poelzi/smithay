# Anvil HDR testing

Anvil carries enough of the smithay HDR pipeline (Phases 1–5 of the HDR
roadmap) to exercise end-to-end client → compositor → shader color
conversion. This document describes what is wired up today, what is still
manual, and how to run a test session.

## What is wired up in anvil

- `wp_color_management_v1` and `wp_color_representation_v1` protocol handlers
  (`ColorManagementState`, `ColorRepresentationState`) registered on the
  display. Clients can attach image descriptions and color-representation
  metadata to their surfaces.
- `WaylandSurfaceRenderElement` snapshots the surface's cached color state
  at construction time and forwards it to the texture on `draw()`, so the
  GLES Phase 4b shader-variant cache dispatches automatically when a client
  sends non-sRGB content.
- The `ANVIL_HDR=1` environment variable opts an output into an HDR10
  preferred image description (BT.2020 + PQ, 0.005–10000 cd/m² luminance,
  203 cd/m² reference). Both `Output::set_preferred_image_description` and
  `ColorManagementState::set_output_image_description` are populated. Clients
  that ask for the preferred description (via
  `wp_color_management_surface_feedback_v1::get_preferred`) receive the HDR
  value and the `preferred_changed` signaling round-trips.

- **Output colour space is committed end to end.** With `ANVIL_HDR=1`, anvil
  calls [`DrmCompositor::set_output_image_description`], which does both
  halves in one step:
  - commits `Colorspace` (BT2020_RGB), `HDR_OUTPUT_METADATA` (ST 2084 / PQ
    with primaries and luminance from the description) and `max bpc` on the
    connector, and
  - hands the same description to the `OutputDamageTracker`, which forwards it
    to every frame via `Frame::set_output_image_description`, so the GLES
    shader converts elements *into* PQ/BT.2020 instead of assuming sRGB.

  Both halves matter. KMS alone gives a display in HDR mode fed sRGB pixels
  (washed out); the renderer alone gives PQ pixels a sink reads as sRGB (very
  dark). Failure to apply the connector properties is non-fatal — anvil logs a
  warning and the output stays SDR rather than going dark.

- **10-bit scanout** is already the default: anvil's `SUPPORTED_FORMATS` puts
  `Abgr2101010` / `Argb2101010` ahead of the 8-bit formats. Set
  `ANVIL_DISABLE_10BIT=1` to force 8-bit, which makes PQ banding obvious.

## What is still manual / not yet wired

- **Connector properties are not re-applied after a modeset or resume.**
  They are committed once when the output is added. A modeset or a
  suspend/resume cycle resets connector state, so HDR is lost until the output
  is re-added. Re-applying on those paths is a focused follow-up.
- **EDID parsing.** Real HDR capability detection from CTA-861 HDR Static
  Metadata / Colorimetry Data Blocks is not done; the `ANVIL_HDR=1` opt-in
  deliberately bypasses it. Note that the NVIDIA driver does not populate the
  sysfs EDID at all, so this has to go through DRM rather than
  `/sys/class/drm/*/edid`.
- **Tone mapping.** The content is converted into the output's colour space,
  but there is no luminance mapping between mastering and display capability.

## Quick start

The fastest path is the automated console harness. From a **bare TTY**
(Ctrl-Alt-F3 — not from inside your desktop session):

```sh
nix develop -c ./anvil/scripts/hdr-console-test.sh
```

It builds anvil, launches it with HDR enabled, verifies the KMS connector
state, the protocol advertisement and the renderer hookup while it runs, shuts
it down, and prints a pass/fail report. Because anvil owns the screen while it
runs, the same report is written to `/tmp/anvil-hdr-report-*.txt` so you can
read it afterwards. Useful flags:

```sh
./anvil/scripts/hdr-console-test.sh --hold          # stay up for eyeballing
./anvil/scripts/hdr-console-test.sh --duration 60   # run longer
./anvil/scripts/hdr-console-test.sh --client 'vkcube --hdr10'
```

A watchdog always kills anvil after `--max-runtime` seconds (default 300).

## The full hardware suite: color mapping, transitions, transforms

The smoke test above checks *state*; the full suite checks *pixels*. Also from
a **bare TTY**:

```sh
nix develop -c ./anvil/scripts/hdr-suite.sh
```

It launches anvil with a control FIFO (`ANVIL_HDR_CI_FIFO`, handled by
`anvil/src/hdr_ci.rs`) and drives a scripted sequence:

1. **Startup KMS state** — Colorspace / HDR metadata as in the smoke test.
2. **Color mapping** — anvil renders a battery of test elements offscreen
   *through the real GPU pipeline* (same renderer, driver, and shader
   variants that feed scanout) at the output's mode, transform, and image
   description, reads the framebuffer back, and compares every patch against
   the CPU color-math reference (`Color32F::convert_color_space`). Probes
   cover sRGB solids converted by the pipeline, pre-converted raw patches
   (identity path), the same colors through the texture/shader path, and the
   damage-tracker clear color.
3. **SDR → HDR → SDR transitions** — several full round trips (`--cycles N`),
   with the KMS connector state *and* the pixel battery re-verified in each
   state, so leaked connector properties or stale shader state show up
   immediately.
4. **Monitor profiles** — the output description is changed at runtime:
   `hdr10` (reference), `hdr10-1000` (1000 cd/m² mastering peak — different
   HDR metadata), `hdr-p3` (Display-P3 + PQ — a different conversion matrix
   and connector Colorspace), and back through `srgb`. Rejected profiles must
   fall back to SDR cleanly; the pixel battery always verifies against the
   description actually applied.
5. **Output transforms** — all eight transforms (`90`, `180`, `270`, and the
   flipped variants) are applied at runtime; orientation corner markers must
   land on the framebuffer corners the transform maps them to, and the color
   battery must still pass. Skip with `--no-transforms`.
6. **Output scaling** — integer and fractional scales (`2`, `1.5`, `1.25`)
   plus a combined rotation + fractional-scale case; the battery is laid out
   in logical coordinates through the production scaling helpers, so
   scale-dependent geometry bugs land here.
7. **Patterns** — every on-screen pattern is displayed as a crash check,
   including `conversion-check` (GPU-converted vs CPU-expected patch pairs —
   any visible horizontal seam is a pipeline bug) and `orientation`.
8. **Clean shutdown** through the control channel.

Every `HDRCI check=…` log line becomes a PASS/FAIL entry in the report
(`/tmp/anvil-hdr-suite-report-*.txt`), so a regression names the exact probe
color, output, transform, and scale. The FIFO commands (`hdr on/off`,
`profile <name>`, `pattern <key>`, `transform <name>`, `scale <factor>`,
`verify`, `quit`) can also be driven by hand for interactive debugging:

```sh
ANVIL_HDR=1 ANVIL_HDR_CI_FIFO=/tmp/anvil-ctl ./target/release/anvil --tty-udev &
echo 'transform 90' > /tmp/anvil-ctl   # anvil creates the FIFO if missing
echo 'verify'       > /tmp/anvil-ctl
```
Once anvil owns the VT your keystrokes go to it, not to the shell, so Ctrl-C
cannot reach the script — the watchdog is what guarantees you get the console
back. To quit anvil yourself: **Ctrl+Alt+Backspace** or **Super+Q**.
Ctrl+Alt+F<n> still switches VT.

## Seeing it with your own eyes

Protocol and KMS checks prove the plumbing; the test patterns prove the result.
The overlay is always available — no env var needed. It starts `Off`, and
**Super+P** cycles it (**Super+Shift+P** goes back). Set `ANVIL_HDR_PATTERN=1`
to start with the ramp already showing; the console harness does this for you.

**Super+H toggles the output between HDR and SDR** while leaving the pattern
untouched. This is the most direct test available: identical pixels, only the
output colour space changes. On a working chain the difference is unmistakable
— highlights above diffuse white appear and the ramp's top end opens up. If the
two look identical, HDR is not actually engaging, whatever the connector
properties claim.

### On banding in the ramp

Some stepping is expected and is the point of the pattern. The ramp draws one
column per output pixel, capped at 1024 — a 10-bit framebuffer holds exactly
1024 code values, so past that there is nothing more to resolve. Fine steps
roughly 4 px wide at 4K *are* 10-bit quantisation. Coarse, obvious bands mean
something upstream reduced the precision — check that the scanout format is
`*2101010` and that `ANVIL_DISABLE_10BIT` is unset.

| Pattern | What it shows |
| --- | --- |
| PQ ramp | 0 → 10000 cd/m² sweep. Should be smooth, no banding, no early clip to white. |
| Luminance staircase | Patches at 1 … 10000 cd/m². Where the steps stop getting brighter is your panel's real peak. |
| Per-channel ramps | R/G/B/W stacked — reveals per-channel clipping and colour casts. |
| Flat highlights | 203 vs 1000 cd/m² side by side. On a working HDR chain the right half is obviously brighter; on an SDR sink they look nearly identical. |

The patches are solid colours written straight into the scanout buffer, so they
deliberately bypass the texture conversion path: what you see is the encoding
the sink is actually handed. That makes them a check on the *output* half of
the pipeline. If the ramp looks like a plain grey wedge that blows out a third
of the way across, the sink is getting sRGB and the connector metadata did not
take effect.

`anvil/scripts/hdr-test.sh` is the older stepped harness: prereq check → build
→ launch → inspection. Run it from the repo root:

```sh
./anvil/scripts/hdr-test.sh            # interactive menu
./anvil/scripts/hdr-test.sh check      # just run prerequisite checks
./anvil/scripts/hdr-test.sh build      # cargo build --release -p anvil
./anvil/scripts/hdr-test.sh run        # launch on TTY with HDR enabled
./anvil/scripts/hdr-test.sh probe      # dump DRM + Wayland state
./anvil/scripts/hdr-test.sh client     # HDR test client instructions
```

The `run` step must be invoked from a bare TTY (Ctrl-Alt-F3 etc.) — anvil
needs exclusive access to DRM + seat, so it won't start inside a graphical
session.

## Prerequisites

- An HDR10-capable display (EDID advertises SMPTE ST 2084 in the HDR Static
  Metadata Data Block and BT.2020 in the Colorimetry Data Block).
- GPU with KMS HDR property support: AMD (amdgpu, Linux ≥ 5.14), Intel
  Gen11+ (≥ 5.15), or NVIDIA ≥ 550.54.14 with `nvidia-drm.modeset=1`.
  Note that the NVIDIA driver leaves the sysfs EDID blob empty and never
  exposes `max bpc` (it picks the output bit depth itself), so inspect
  connectors with `drm_info` rather than `/sys/class/drm/*/edid`.
- Mesa ≥ 23 for 10-bit RGB scanout.
- `vk_hdr_layer` (`github.com/KhronosGroup/vk_hdr_layer`) plus an HDR-capable
  Vulkan client (e.g. `vkcube --hdr10`).

## Test recipe

1. Boot to a bare TTY.
2. `ANVIL_HDR=1 cargo run --release -p anvil -- --tty-udev`
   (anvil's default features already include `udev`, `egl`, `xwayland`, `winit`,
   and `x11`; these transitively pull in all the smithay renderer / backend
   features needed. Add `--no-default-features --features udev,egl,xwayland`
   if you want a slimmer build.)
3. In the anvil session, run `vkcube --hdr10` wrapped by the `vk_hdr_layer`
   script.
4. Verify the protocol flow:
   - `wayland-info` against the anvil socket reports `wp_color_manager_v1`
     advertising `parametric`, `set_mastering_display_primaries`, and
     `extended_target_volume` features plus `st2084_pq` and `bt2020` in the
     supported named sets.
   - vkcube receives a `preferred_changed` event with the HDR10 identity on
     its first `get_preferred` call.
5. Enable trace-level logging to watch the shader variant cache populate:
   `RUST_LOG=smithay::backend::renderer::gles=trace ANVIL_HDR=1 …`
   — the first HDR-attached surface draw triggers a lazy
   `variants_for_color` compile.

## Known caveats today

- Without the `Frame::set_output_image_description` hookup, `vkcube`'s HDR
  output will be color-converted to sRGB, not forwarded as HDR — expect
  compressed highlights, which validates that the pipeline is *running*
  but not yet *correct* for an HDR sink.
- `ANVIL_HDR=1` affects every connected output. In a mixed-capability
  multi-monitor setup, drive a single HDR monitor only.

## Files worth reading

- `smithay::backend::renderer::gles::shaders::color` — the GLSL snippets
  and the `ColorVariantKey` derivation.
- `smithay::backend::renderer::gles::shaders::build_tex_shader_source` —
  how the `#define` preamble and helper snippets combine into the final
  fragment shader.
- `smithay::backend::drm::color` — the KMS HDR property builders
  (`HdrOutputMetadata`, `DrmColorspace`, `recommended_max_bpc`).
- `smithay::wayland::color_management` — the protocol-state handlers.
- `smithay::utils::color` — the renderer-agnostic color primitives used on
  both the renderer and DRM sides.
