#!/usr/bin/env bash
# HDR pipeline test harness for anvil.
#
# Stepped test script: prereq check → build → launch → inspection.
# Run from the smithay repo root:  ./anvil/scripts/hdr-test.sh
#
# Subcommands:
#   check         Prerequisites only
#   build         cargo build --release -p anvil
#   run           Launch anvil with ANVIL_HDR=1 on TTY (udev backend)
#   run-winit     Launch anvil --winit (quick smoke test, no real HDR)
#   probe         Dump drm_info / wayland-info state for a running session
#   client        Print commands to launch an HDR test client
#   (no arg)      Interactive menu

set -u

# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------

C_RESET='\033[0m'
C_BOLD='\033[1m'
C_GREEN='\033[32m'
C_YELLOW='\033[33m'
C_RED='\033[31m'
C_BLUE='\033[34m'
C_DIM='\033[2m'

msg()   { printf '%b\n' "${C_BLUE}==>${C_RESET} $*"; }
ok()    { printf '%b\n' "${C_GREEN}  ok${C_RESET} $*"; }
warn()  { printf '%b\n' "${C_YELLOW}  !!${C_RESET} $*"; }
fail()  { printf '%b\n' "${C_RED} FAIL${C_RESET} $*"; }
bold()  { printf '%b\n' "${C_BOLD}$*${C_RESET}"; }
dim()   { printf '%b\n' "${C_DIM}$*${C_RESET}"; }

prompt_continue() {
    local question="${1:-Continue?}"
    printf '%b ' "${C_BOLD}${question} [y/N]${C_RESET}"
    read -r answer
    [[ "$answer" =~ ^[Yy]$ ]]
}

# Locate the smithay repo root. The script lives at anvil/scripts/.
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" &>/dev/null && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/../.." &>/dev/null && pwd)"

if [[ ! -f "${REPO_ROOT}/Cargo.toml" ]]; then
    fail "Can't find smithay repo root (expected at ${REPO_ROOT})"
    exit 1
fi

cd "${REPO_ROOT}"

# ---------------------------------------------------------------------------
# check: prerequisites
# ---------------------------------------------------------------------------

cmd_check() {
    local ok_count=0 warn_count=0 fail_count=0

    msg "Checking kernel version (≥ 5.14 required for HDR_OUTPUT_METADATA on AMD; ≥ 5.15 Intel Gen11+)"
    local kver
    kver=$(uname -r)
    local kmajor=${kver%%.*}
    local krest=${kver#*.}
    local kminor=${krest%%.*}
    if (( kmajor > 5 )) || (( kmajor == 5 && kminor >= 14 )); then
        ok "kernel ${kver}"
        ok_count=$((ok_count+1))
    else
        warn "kernel ${kver} — HDR_OUTPUT_METADATA property likely absent"
        warn_count=$((warn_count+1))
    fi

    msg "Checking DRM devices"
    if [[ ! -d /dev/dri ]]; then
        fail "/dev/dri missing — DRM subsystem not available"
        fail_count=$((fail_count+1))
    else
        local cards
        cards=$(ls /dev/dri/card* 2>/dev/null || true)
        if [[ -z "$cards" ]]; then
            fail "no /dev/dri/card* nodes found"
            fail_count=$((fail_count+1))
        else
            ok "found: $cards"
            ok_count=$((ok_count+1))
        fi
    fi

    msg "Checking DRM driver"
    local drm_driver=""
    for sys in /sys/class/drm/card*/device/driver; do
        [[ -L "$sys" ]] || continue
        drm_driver=$(basename "$(readlink "$sys")")
        bold "  card $(dirname "$(dirname "$sys")" | xargs basename) → $drm_driver"
    done
    case "$drm_driver" in
        amdgpu | i915 | xe)
            ok "$drm_driver — native KMS HDR property support"
            ok_count=$((ok_count+1))
            ;;
        nvidia | nvidia-drm)
            # NVIDIA exposes HDR_OUTPUT_METADATA / Colorspace / max bpc
            # since driver 550.54.14 (Feb 2024), on both the proprietary
            # and nvidia-open kernel modules, provided nvidia-drm.modeset=1.
            # Before that it was KMS-silent and only Vulkan HDR worked.
            local nv_version=""
            if [[ -r /sys/module/nvidia/version ]]; then
                nv_version=$(cat /sys/module/nvidia/version 2>/dev/null)
            elif [[ -r /proc/driver/nvidia/version ]]; then
                nv_version=$(awk '/Kernel Module/{for(i=1;i<=NF;i++) if($i ~ /^[0-9]+\.[0-9]+\.[0-9]+$/){print $i; exit}}' /proc/driver/nvidia/version)
            fi

            # /sys/module/nvidia_drm/parameters/modeset is mode 0400 on most
            # installs, so an unreadable file tells us nothing about its value —
            # defaulting to "0" here reports a working system as broken.
            # Fall back to the authoritative signal instead: nvidia_drm only
            # registers DRM connectors when KMS is active, so the presence of
            # /sys/class/drm/card*-* proves modeset is on.
            # (plain array glob rather than `compgen -G`, which misreports
            # under some bash builds)
            local modeset
            local drm_connectors=(/sys/class/drm/card*-*/status)
            if [[ -r /sys/module/nvidia_drm/parameters/modeset ]]; then
                modeset=$(cat /sys/module/nvidia_drm/parameters/modeset 2>/dev/null)
            elif [[ -e "${drm_connectors[0]:-}" ]]; then
                modeset="Y"
            else
                modeset="unknown"
            fi

            dim "  driver version: ${nv_version:-unknown}"
            dim "  nvidia_drm.modeset: ${modeset}"

            # Parse major.minor — versions like "550.54.14" or "570.86.16".
            local nv_major="${nv_version%%.*}"
            local nv_rest="${nv_version#*.}"
            local nv_minor="${nv_rest%%.*}"

            if [[ "$modeset" == "unknown" ]]; then
                warn "couldn't determine nvidia_drm.modeset (param unreadable and no DRM connectors present)"
                warn_count=$((warn_count+1))
            elif [[ "$modeset" != "Y" && "$modeset" != "1" ]]; then
                warn "nvidia_drm.modeset is not enabled — set hardware.nvidia.modesetting.enable = true (NixOS) or add 'nvidia-drm.modeset=1' to the kernel cmdline"
                warn_count=$((warn_count+1))
            elif [[ -z "$nv_version" ]]; then
                warn "couldn't read nvidia driver version (non-standard install?)"
                warn_count=$((warn_count+1))
            elif (( nv_major > 550 )) || (( nv_major == 550 && nv_minor >= 54 )); then
                ok "$drm_driver $nv_version with modeset=$modeset — supports HDR KMS properties"
                ok_count=$((ok_count+1))
            else
                warn "nvidia $nv_version predates HDR KMS support (need ≥ 550.54.14, Feb 2024)"
                warn_count=$((warn_count+1))
            fi
            dim "  (ref: https://forums.developer.nvidia.com/t/hdr-output-metadata-not-exposed-in-drm-info/364254)"
            ;;
        nouveau)
            warn "nouveau driver — HDR scanout is not recommended (KMS props may exist but the path is untested)"
            warn_count=$((warn_count+1))
            ;;
        "")
            warn "no DRM driver found"
            warn_count=$((warn_count+1))
            ;;
        *)
            warn "driver '$drm_driver' — unknown HDR capability; check the drm_info probe below for authoritative answer"
            warn_count=$((warn_count+1))
            ;;
    esac

    msg "Checking for HDR KMS properties on connectors"
    local saw_hdr_prop=0
    if command -v drm_info &>/dev/null; then
        local drm_info_out
        drm_info_out=$(drm_info 2>/dev/null || true)
        for prop in "HDR_OUTPUT_METADATA" "Colorspace" "max bpc"; do
            if grep -q "\"$prop\"" <<<"$drm_info_out"; then
                ok "connector exposes '$prop'"
                saw_hdr_prop=$((saw_hdr_prop+1))
            elif [[ "$prop" == "max bpc" && "$drm_driver" == nvidia* ]]; then
                # The NVIDIA driver never exposes "max bpc"; it picks the output
                # bit depth internally. Absence here is not a deficiency.
                dim "  'max bpc' absent — expected on NVIDIA, which manages output bpc itself"
            else
                warn "no connector exposes '$prop'"
            fi
        done
        if (( saw_hdr_prop > 0 )); then
            ok_count=$((ok_count+1))
        else
            warn_count=$((warn_count+1))
        fi
    else
        warn "drm_info not installed — install it (pkg: drm_info or drm-info) for the protocol probe step"
        warn_count=$((warn_count+1))
    fi

    msg "Checking display HDR capability"
    local saw_hdr_edid=0 saw_sysfs_edid=0
    if command -v edid-decode &>/dev/null; then
        for edid in /sys/class/drm/card*/edid; do
            [[ -s "$edid" ]] || continue
            saw_sysfs_edid=$((saw_sysfs_edid+1))
            if edid-decode < "$edid" 2>/dev/null | grep -q "HDR Static Metadata Data Block"; then
                ok "$(dirname "$edid" | xargs basename) advertises HDR static metadata"
                saw_hdr_edid=$((saw_hdr_edid+1))
            fi
        done
    fi

    # The proprietary NVIDIA driver leaves the sysfs EDID blob empty, so an
    # absent/zero-length file means "not exposed here", NOT "display is SDR".
    # Fall back to what the kernel actually has on the connector, via drm_info.
    if (( saw_sysfs_edid == 0 )) && command -v drm_info &>/dev/null; then
        dim "  sysfs EDID unavailable (normal on NVIDIA) — falling back to drm_info"
        local drm_hdr
        drm_hdr=$(drm_info 2>/dev/null || true)
        if grep -qE "EOTF: SMPTE ST 2084|Static Metadata Type 1" <<<"$drm_hdr"; then
            ok "connector is driving HDR now (ST 2084 / PQ metadata committed)"
            saw_hdr_edid=$((saw_hdr_edid+1))
        elif grep -qE '"Colorspace".*= BT2020' <<<"$drm_hdr"; then
            ok "connector is in a BT.2020 colorspace"
            saw_hdr_edid=$((saw_hdr_edid+1))
        fi
    fi

    if (( saw_hdr_edid > 0 )); then
        ok_count=$((ok_count+1))
    elif (( saw_sysfs_edid == 0 )); then
        warn "couldn't read display EDID and no HDR metadata is currently committed — capability undetermined"
        warn_count=$((warn_count+1))
    else
        warn "no connected display advertises HDR static metadata — content will still flow but won't be seen as HDR"
        warn_count=$((warn_count+1))
    fi

    msg "Checking Rust toolchain"
    if command -v cargo &>/dev/null; then
        ok "$(cargo --version)"
        ok_count=$((ok_count+1))
    else
        fail "cargo not found"
        fail_count=$((fail_count+1))
    fi

    msg "Checking build system libs (pkg-config)"
    local missing=()
    # NB: these are pkg-config module names, which do not always match the
    # distro package name — libxkbcommon ships a module called "xkbcommon".
    for lib in libseat libudev libinput libdrm gbm egl glesv2 pixman-1 xkbcommon wayland-server; do
        if ! pkg-config --exists "$lib" 2>/dev/null; then
            missing+=("$lib")
        fi
    done
    if (( ${#missing[@]} == 0 )); then
        ok "all build libs present"
        ok_count=$((ok_count+1))
    else
        warn "missing pkg-config packages: ${missing[*]}"
        warn_count=$((warn_count+1))
    fi

    msg "Checking Wayland inspection tools"
    for tool in wayland-info drm_info edid-decode; do
        if command -v "$tool" &>/dev/null; then
            ok "$tool"
        else
            dim "  (missing) $tool"
        fi
    done

    msg "Checking HDR test client"
    if command -v vkcube &>/dev/null; then
        ok "vkcube available (pass --hdr10 with vk_hdr_layer to stream HDR)"
    else
        dim "  (missing) vkcube — see 'hdr-test.sh client' for install tips"
    fi

    echo
    bold "Summary: ${ok_count} ok, ${warn_count} warnings, ${fail_count} failures"
    if (( fail_count > 0 )); then
        echo
        fail "Hard prerequisites missing — fix the failures above before running anvil."
        return 1
    fi
    if (( warn_count > 0 )); then
        warn "Some soft prerequisites missing; HDR may degrade or fall back to sRGB. Proceed if you're comfortable."
    fi
    return 0
}

# ---------------------------------------------------------------------------
# build
# ---------------------------------------------------------------------------

cmd_build() {
    msg "Building anvil in release mode"
    # anvil's default feature set already includes egl, winit, x11, udev,
    # xwayland, which in turn pull in smithay's renderer_gl / renderer_pixman
    # / backend_drm / backend_gbm / backend_vulkan. A plain `-p anvil` with
    # defaults is what we want for the HDR demo.
    bold "cargo build --release -p anvil"
    echo
    cargo build --release -p anvil
}

# ---------------------------------------------------------------------------
# run (TTY udev backend)
# ---------------------------------------------------------------------------

cmd_run() {
    msg "Launch preflight"
    local logfile="/tmp/anvil-hdr-$(date +%Y%m%d-%H%M%S).log"

    bold "Recommended invocation:"
    cat <<EOF

  # Run from a bare TTY (Ctrl-Alt-F3 etc.). Do NOT run from within a
  # graphical session — anvil needs exclusive access to DRM + seat.

  cd ${REPO_ROOT}
  ANVIL_HDR=1 \\
    RUST_LOG='smithay::backend::renderer::gles=debug,smithay::wayland::color_management=debug,anvil=info' \\
    RUST_BACKTRACE=1 \\
    ./target/release/anvil --tty-udev 2>&1 | tee ${logfile}

EOF
    bold "Quick checks while running (in another TTY or over SSH):"
    cat <<EOF

  # WAYLAND_DISPLAY is auto-generated by anvil (usually wayland-1). Find it:
  WD=\$(ls /run/user/\$(id -u)/wayland-* 2>/dev/null | head -1 | xargs -I{} basename {})

  # Protocol advertisement (expect wp_color_manager_v1, wp_color_representation_manager_v1):
  WAYLAND_DISPLAY=\$WD wayland-info | grep -E 'wp_color|wp_color_representation'

  # KMS HDR property state:
  sudo drm_info | grep -A 2 -E 'HDR_OUTPUT_METADATA|Colorspace|max bpc'

  # Shader-variant activity (debug log output from anvil's log file):
  grep -i 'variants_for_color\\|color_conversion' ${logfile}

EOF
    dim "Log file: ${logfile}"
    echo
    if prompt_continue "Launch anvil now?"; then
        export ANVIL_HDR=1
        export RUST_LOG='smithay::backend::renderer::gles=debug,smithay::wayland::color_management=debug,anvil=info'
        export RUST_BACKTRACE=1
        msg "Launching — exit with Ctrl+Alt+Backspace or Super+Q (anvil quit bindings)."
        # shellcheck disable=SC2086
        ./target/release/anvil --tty-udev 2>&1 | tee "${logfile}"
    else
        dim "Skipped."
    fi
}

# ---------------------------------------------------------------------------
# run-winit: smoke test via a winit window (X11 or nested Wayland).
# No real HDR here — just verifies the protocol is exposed and the shader
# dispatch doesn't crash.
# ---------------------------------------------------------------------------

cmd_run_winit() {
    msg "Winit smoke test"
    cat <<EOF

This runs anvil as a nested client inside your current X11 / Wayland
session. You won't see real HDR — the host compositor owns the final scan
out — but it's a safe way to verify:

  - the wp_color_manager_v1 global is advertised
  - the GLES shader variant cache doesn't crash when an HDR client attaches

EOF
    if prompt_continue "Launch anvil --winit?"; then
        export ANVIL_HDR=1
        export RUST_LOG='smithay::backend::renderer::gles=debug,smithay::wayland::color_management=debug'
        export RUST_BACKTRACE=1
        msg "Launching — close the window to exit."
        ./target/release/anvil --winit
    fi
}

# ---------------------------------------------------------------------------
# probe: dump useful state for an already-running anvil
# ---------------------------------------------------------------------------

cmd_probe() {
    msg "Probing DRM / Wayland state"

    local wd=""
    for sock in /run/user/$(id -u)/wayland-*; do
        [[ -S "$sock" ]] || continue
        wd=$(basename "$sock")
        break
    done
    if [[ -z "$wd" ]]; then
        warn "no Wayland socket found under /run/user/$(id -u)/ — is anvil running?"
    else
        ok "Found Wayland socket: $wd"
    fi

    echo
    bold "=== KMS HDR properties (sudo drm_info | grep …) ==="
    if command -v drm_info &>/dev/null; then
        sudo drm_info 2>/dev/null \
            | awk '/HDR_OUTPUT_METADATA|Colorspace|max bpc/ {print; for(i=0;i<2;i++){getline; print}}' \
            || warn "drm_info returned no matches"
    else
        warn "drm_info not installed"
    fi

    echo
    bold "=== Wayland color-management advertisement ==="
    if [[ -n "$wd" ]] && command -v wayland-info &>/dev/null; then
        WAYLAND_DISPLAY="$wd" wayland-info 2>/dev/null \
            | grep -E -A 8 'wp_color_manager_v1|wp_color_representation_manager_v1' \
            || warn "protocol not exposed (anvil not running or built without color-management)"
    else
        warn "wayland-info not installed or no Wayland socket"
    fi

    echo
    bold "=== Connected outputs ==="
    for edid in /sys/class/drm/card*/edid; do
        [[ -s "$edid" ]] || continue
        local conn
        conn=$(basename "$(dirname "$edid")")
        printf '%s:\n' "$conn"
        if command -v edid-decode &>/dev/null; then
            edid-decode < "$edid" 2>/dev/null \
                | grep -E "Manufacturer|Monitor name|HDR Static Metadata|Colorimetry|BT\.2020|DCI-P3|Display P3|PQ|HLG" \
                | sed 's/^/    /'
        fi
    done
}

# ---------------------------------------------------------------------------
# client: how to launch an HDR-capable Vulkan client
# ---------------------------------------------------------------------------

cmd_client() {
    bold "Launching an HDR test client inside a running anvil session"
    cat <<'EOF'

1. Install vk_hdr_layer:

     git clone https://github.com/Zamundaaa/VK_hdr_layer
     cd VK_hdr_layer
     meson setup --prefix=/usr build
     sudo meson install -C build

2. Make sure vkcube is available (usually in mesa-utils or vulkan-tools).

3. From inside anvil's session (another terminal, export WAYLAND_DISPLAY):

     WD=$(ls /run/user/$(id -u)/wayland-* | head -1 | xargs -I{} basename {})
     export WAYLAND_DISPLAY=$WD

     # Run vkcube with the HDR layer:
     ENABLE_HDR_WSI=1 vkcube

     # Or use the layer's wrapper script if installed:
     enable-hdr-layer vkcube

4. Observe in anvil's log:

     [DEBUG smithay::backend::renderer::gles ...] variants_for_color: new shader
     [DEBUG smithay::wayland::color_management ...] set_image_description …

5. Other useful HDR clients:

     mpv --vo=gpu-next --target-colorspace-hint=yes  # play HDR video
     gamescope -W 3840 -H 2160 --hdr-enabled -- steam  # nested compositor

EOF
}

# ---------------------------------------------------------------------------
# interactive menu
# ---------------------------------------------------------------------------

menu() {
    while true; do
        echo
        bold "Smithay HDR test menu"
        cat <<EOF

  1) Check prerequisites
  2) Build anvil (release)
  3) Run anvil on TTY (real HDR path)
  4) Run anvil --winit (nested smoke test)
  5) Probe running anvil / DRM state
  6) HDR client launch instructions
  q) Quit

EOF
        printf 'Choice: '
        read -r choice
        case "$choice" in
            1) cmd_check; prompt_continue "Press Enter to return to menu" || true ;;
            2) cmd_build; prompt_continue "Press Enter to return to menu" || true ;;
            3) cmd_run ;;
            4) cmd_run_winit ;;
            5) cmd_probe; prompt_continue "Press Enter to return to menu" || true ;;
            6) cmd_client; prompt_continue "Press Enter to return to menu" || true ;;
            q|Q) exit 0 ;;
            *) warn "Unknown choice: $choice" ;;
        esac
    done
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

case "${1:-menu}" in
    check)      cmd_check ;;
    build)      cmd_build ;;
    run)        cmd_run ;;
    run-winit)  cmd_run_winit ;;
    probe)      cmd_probe ;;
    client)     cmd_client ;;
    menu|"")    menu ;;
    -h|--help|help)
        cat <<EOF
Usage: $0 [subcommand]

Subcommands:
  check       Run prerequisite checks (kernel, GPU, DRM properties, EDID, libs)
  build       cargo build --release -p anvil  (default features)
  run         Launch anvil --tty-udev with ANVIL_HDR=1 + debug logging
  run-winit   Launch anvil --winit (nested smoke test, no real HDR)
  probe       Dump DRM HDR properties + Wayland color-management advertisement
  client      Print instructions for running an HDR test client

With no argument, opens an interactive menu.
EOF
        ;;
    *)
        fail "Unknown subcommand: $1"
        exit 1
        ;;
esac
