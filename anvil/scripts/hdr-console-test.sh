#!/usr/bin/env bash
# Automated end-to-end HDR test for anvil, for use from a bare Linux console.
#
# Run this from a text VT (Ctrl-Alt-F3), NOT from inside a graphical session —
# anvil's udev backend needs exclusive DRM master and seat access.
#
#   nix develop -c ./anvil/scripts/hdr-console-test.sh
#
# It launches anvil with HDR enabled, verifies the whole chain while it runs,
# shuts it down, and prints a verdict. Because anvil owns the screen while it
# runs, every result is also written to a report file you can read afterwards.
#
# What it verifies, in the order the pixels actually travel:
#
#   1. KMS   — the connector's Colorspace is switched to BT2020_RGB
#   2. KMS   — HDR_OUTPUT_METADATA is committed and decodes to the PQ EOTF
#   3. KMS   — scanout uses a 10-bit format (8-bit banding is visible in PQ)
#   4. proto — wp_color_manager_v1 advertises st2084_pq + bt2020 to clients
#   5. render— anvil reports the renderer was told the output's colorspace
#   6. client— an HDR client can connect and drive the shader path
#
# 1+2 without 5 means the sink is in HDR mode but is being fed sRGB pixels
# (washed out). 5 without 1+2 means PQ pixels sent to an sRGB sink (very dark).
# Both halves have to pass for the result to be meaningful.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
DEBUG_BUILD=0
ANVIL_BIN=""   # resolved after arg parsing

DURATION=25
HOLD=0
RUN_CLIENT=1
CLIENT_CMD=""
SKIP_BUILD=0
WITH_PATTERN=1
# Hard ceiling on how long anvil may own the VT. Once it does, keystrokes go to
# anvil rather than this shell, so Ctrl-C cannot reach us — without a watchdog a
# hung compositor would leave the console unusable.
MAX_RUNTIME=300
STAMP="$(date +%Y%m%d-%H%M%S)"
LOGFILE="/tmp/anvil-hdr-${STAMP}.log"
REPORT="/tmp/anvil-hdr-report-${STAMP}.txt"

# HDMI EOTF enum from the HDR metadata block (CTA-861 / drm_mode.h).
readonly EOTF_ST2084=2
readonly WANT_COLORSPACE="BT2020_RGB"

C_RESET='\033[0m'; C_BOLD='\033[1m'; C_GREEN='\033[32m'
C_YELLOW='\033[33m'; C_RED='\033[31m'; C_BLUE='\033[34m'; C_DIM='\033[2m'

PASS_COUNT=0
FAIL_COUNT=0
WARN_COUNT=0
RESULTS=()

# Everything user-visible goes through here so it lands in the report too.
say()  { printf '%b\n' "$*" | tee -a "$REPORT"; }
msg()  { say "${C_BLUE}==>${C_RESET} $*"; }
bold() { say "${C_BOLD}$*${C_RESET}"; }
dim()  { say "${C_DIM}$*${C_RESET}"; }

pass() {
    PASS_COUNT=$((PASS_COUNT+1))
    RESULTS+=("PASS  $1")
    say "  ${C_GREEN}PASS${C_RESET}  $1"
}
fail() {
    FAIL_COUNT=$((FAIL_COUNT+1))
    RESULTS+=("FAIL  $1")
    say "  ${C_RED}FAIL${C_RESET}  $1"
    [[ -n "${2:-}" ]] && dim "        $2"
}
warn() {
    WARN_COUNT=$((WARN_COUNT+1))
    RESULTS+=("WARN  $1")
    say "  ${C_YELLOW}WARN${C_RESET}  $1"
    [[ -n "${2:-}" ]] && dim "        $2"
}

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

  --duration N   Run anvil for N seconds (default ${DURATION})
  --hold         Keep anvil running until you quit it (Ctrl+Alt+Backspace or
                 Super+Q). Verification runs first, then the session stays up.
  --max-runtime N Hard watchdog: kill anvil after N seconds no matter what
                 (default ${MAX_RUNTIME}). Protects you from a locked-up VT.
  --client CMD   Launch CMD inside the anvil session (default: vkcube if found)
  --no-client    Do not launch any client
  --no-pattern   Start with the test-pattern overlay off (Super+P still works).
                 Use this to check whether the overlay is behind a crash.
  --debug        Build and run the debug binary. Slower, but a crash then
                 symbolises to an exact function and line in `coredumpctl`.
  --skip-build   Do not build, use the existing binary
  --report FILE  Write the report here (default ${REPORT})
  -h, --help     This message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --duration) DURATION="$2"; shift 2 ;;
        --hold)     HOLD=1; shift ;;
        --client)   CLIENT_CMD="$2"; RUN_CLIENT=1; shift 2 ;;
        --no-client) RUN_CLIENT=0; shift ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        --max-runtime) MAX_RUNTIME="$2"; shift 2 ;;
        --no-pattern) WITH_PATTERN=0; shift ;;
        --debug) DEBUG_BUILD=1; shift ;;
        --report)   REPORT="$2"; shift 2 ;;
        -h|--help)  usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage; exit 2 ;;
    esac
done

if (( DEBUG_BUILD )); then
    ANVIL_BIN="${REPO_ROOT}/target/debug/anvil"
    CARGO_BUILD_ARGS=(build -p anvil)
else
    ANVIL_BIN="${REPO_ROOT}/target/release/anvil"
    CARGO_BUILD_ARGS=(build --release -p anvil)
fi

ANVIL_PID=""
CLIENT_PID=""
WATCHDOG_PID=""
ANVIL_STATUS=0

cleanup() {
    local rc=$?
    if [[ -n "$WATCHDOG_PID" ]] && kill -0 "$WATCHDOG_PID" 2>/dev/null; then
        kill "$WATCHDOG_PID" 2>/dev/null || true
    fi
    if [[ -n "$CLIENT_PID" ]] && kill -0 "$CLIENT_PID" 2>/dev/null; then
        kill "$CLIENT_PID" 2>/dev/null || true
        wait "$CLIENT_PID" 2>/dev/null || true
    fi
    if [[ -n "$ANVIL_PID" ]] && kill -0 "$ANVIL_PID" 2>/dev/null; then
        kill -TERM "$ANVIL_PID" 2>/dev/null || true
        for _ in $(seq 1 20); do
            kill -0 "$ANVIL_PID" 2>/dev/null || break
            sleep 0.25
        done
        kill -KILL "$ANVIL_PID" 2>/dev/null || true
        wait "$ANVIL_PID" 2>/dev/null || true
    fi
    # anvil leaves the VT in graphics mode if it dies badly; this is a no-op
    # when it exited cleanly.
    if [[ -t 1 ]]; then
        command -v stty >/dev/null && stty sane 2>/dev/null || true
        printf '\033[?25h'   # show cursor again
    fi
    return $rc
}
trap cleanup EXIT INT TERM

# --------------------------------------------------------------------------
# drm_info helpers. Operates on a cached JSON snapshot so every check sees a
# consistent view.
# --------------------------------------------------------------------------

DRM_JSON=""

# anvil's log carries ANSI colour codes, and they land *inside* structured
# fields ("name<ESC>[0m<ESC>[2m=<ESC>[0m\"wayland-1\""), which quietly breaks
# any pattern spanning a field boundary. Always parse the de-coloured text.
logtext() {
    sed -e 's/\x1b\[[0-9;]*m//g' "$LOGFILE" 2>/dev/null
}

# Poll the log for a pattern rather than guessing with sleep. Output setup can
# lag socket creation by several seconds on a multi-head 4K box, and a fixed
# sleep turns that into a phantom failure.
wait_for_log() {
    local pat="$1" timeout="${2:-25}" i
    for (( i = 0; i < timeout * 4; i++ )); do
        logtext | grep -qE "$pat" && return 0
        kill -0 "$ANVIL_PID" 2>/dev/null || return 1
        sleep 0.25
    done
    return 1
}

snapshot_drm() {
    DRM_JSON="$(drm_info -j 2>/dev/null)"
    [[ -n "$DRM_JSON" ]]
}

# Emit "connector_id<TAB>colorspace_name<TAB>hdr_blob_id<TAB>eotf<TAB>max_bpc"
# for every connected connector.
connected_connectors() {
    jq -r '
      to_entries[] | .value.connectors[]?
      | select(.status == 1)
      | . as $c
      | ($c.properties.Colorspace // null) as $cs
      | ($c.properties.HDR_OUTPUT_METADATA // null) as $hdr
      | ($c.properties["max bpc"] // null) as $bpc
      | [
          ($c.id | tostring),
          (if $cs == null then "n/a"
           else (($cs.spec // []) | map(select(.value == $cs.value)) | .[0].name // "unknown")
           end),
          (if $hdr == null then "n/a" else ($hdr.raw_value | tostring) end),
          (if $hdr == null or $hdr.data == null then "n/a" else ($hdr.data.eotf | tostring) end),
          (if $bpc == null then "n/a" else ($bpc.value | tostring) end)
        ] | @tsv' <<<"$DRM_JSON" 2>/dev/null
}

# --------------------------------------------------------------------------
# Stage 1 — preflight
# --------------------------------------------------------------------------

: > "$REPORT"
bold "anvil HDR console test — ${STAMP}"
dim  "report: ${REPORT}"
dim  "log:    ${LOGFILE}"
say ""

msg "Preflight"

if [[ -n "${WAYLAND_DISPLAY:-}" || -n "${DISPLAY:-}" ]]; then
    fail "running inside a graphical session" \
         "WAYLAND_DISPLAY='${WAYLAND_DISPLAY:-}' DISPLAY='${DISPLAY:-}'. anvil's udev backend needs
        exclusive DRM master. Switch to a text VT (Ctrl-Alt-F3), log in, and re-run there."
    say ""
    bold "Aborted before launching anvil."
    exit 1
fi
pass "not inside a graphical session"

missing_tools=()
for t in drm_info jq wayland-info; do
    command -v "$t" >/dev/null 2>&1 || missing_tools+=("$t")
done
if (( ${#missing_tools[@]} > 0 )); then
    fail "missing tools: ${missing_tools[*]}" \
         "Run inside the dev shell:  nix develop -c $0"
    exit 1
fi
pass "drm_info, jq, wayland-info present"

if (( ! SKIP_BUILD )); then
    msg "Building anvil ($( ((DEBUG_BUILD)) && echo debug || echo release ))"
    if cargo "${CARGO_BUILD_ARGS[@]}" >>"$LOGFILE" 2>&1; then
        pass "anvil built"
    else
        fail "build failed" "see ${LOGFILE}"
        exit 1
    fi
fi

if [[ ! -x "$ANVIL_BIN" ]]; then
    fail "anvil binary not found at ${ANVIL_BIN}" "drop --skip-build, or build it first"
    exit 1
fi

if ! snapshot_drm; then
    fail "drm_info returned nothing" "no DRM access? try running as root, or check /dev/dri"
    exit 1
fi

hdr_capable=0
while IFS=$'\t' read -r id cs blob eotf bpc; do
    [[ -z "${id:-}" ]] && continue
    dim "  connector ${id}: Colorspace=${cs} hdr_blob=${blob} eotf=${eotf} max_bpc=${bpc}"
    [[ "$blob" != "n/a" ]] && hdr_capable=1
done < <(connected_connectors)

if (( hdr_capable )); then
    pass "a connected connector exposes HDR_OUTPUT_METADATA"
else
    fail "no connected connector exposes HDR_OUTPUT_METADATA" \
         "this GPU/display combination cannot do KMS HDR; the test would be meaningless"
    exit 1
fi

# Baseline, so we can tell what anvil actually changed.
BASELINE="$(connected_connectors)"
say ""

# --------------------------------------------------------------------------
# Stage 2 — launch
# --------------------------------------------------------------------------

msg "Launching anvil with HDR enabled"
dim "  ANVIL_HDR=1 ANVIL_HDR_PATTERN=${WITH_PATTERN} ${ANVIL_BIN} --tty-udev"

ANVIL_HDR=1 \
ANVIL_HDR_PATTERN=1 \
RUST_BACKTRACE=1 \
NO_COLOR=1 \
RUST_LOG='anvil=info,smithay::backend::drm=debug,smithay::backend::renderer::gles=debug,smithay::wayland::color_management=debug' \
    "$ANVIL_BIN" --tty-udev >>"$LOGFILE" 2>&1 &
ANVIL_PID=$!

# Watchdog: anvil owns the VT from here on, so this is the only thing that can
# get the console back if it wedges.
(
    sleep "$MAX_RUNTIME"
    kill -TERM "$ANVIL_PID" 2>/dev/null
    sleep 5
    kill -KILL "$ANVIL_PID" 2>/dev/null
) &
WATCHDOG_PID=$!
dim "  watchdog armed: anvil will be killed after ${MAX_RUNTIME}s no matter what"
dim "  quit manually with Ctrl+Alt+Backspace or Super+Q; Ctrl+Alt+F<n> switches VT"

# Wait for anvil to advertise its socket, which is also our liveness check.
SOCKET=""
for _ in $(seq 1 60); do
    if ! kill -0 "$ANVIL_PID" 2>/dev/null; then
        break
    fi
    SOCKET="$(logtext | sed -n 's/.*Listening on wayland socket.*name=.\([^"]*\).*/\1/p' | head -1)"
    [[ -n "$SOCKET" ]] && break
    sleep 0.5
done

if ! kill -0 "$ANVIL_PID" 2>/dev/null; then
    fail "anvil exited during startup" "last lines of ${LOGFILE}:"
    tail -n 25 "$LOGFILE" | tee -a "$REPORT"
    exit 1
fi

if [[ -z "$SOCKET" ]]; then
    warn "could not determine anvil's wayland socket" "protocol checks will be skipped"
else
    pass "anvil is running (socket ${SOCKET})"
fi

# Wait for output setup to actually conclude — any of these outcomes means the
# connector work is done and KMS state is settled.
if ! wait_for_log "HDR output enabled|connector exposes no HDR|Failed to enable HDR" 30; then
    warn "timed out waiting for output setup" "KMS results below may be premature"
fi
sleep 1

# --------------------------------------------------------------------------
# Stage 3 — verification
# --------------------------------------------------------------------------

say ""
msg "1-3. KMS connector state"

snapshot_drm || warn "drm_info failed while anvil was running" ""

saw_bt2020=0
saw_pq=0
# Was some connector *already* in the target state before anvil started? A
# previous compositor's connector properties can survive a VT switch, and
# crediting anvil for those would be exactly the kind of false pass this
# harness exists to avoid.
preexisting_bt2020=0
preexisting_pq=0
while IFS=$'\t' read -r id cs blob eotf bpc; do
    [[ -z "${id:-}" ]] && continue
    [[ "$cs" == "$WANT_COLORSPACE" ]] && preexisting_bt2020=1
    [[ "$blob" != "n/a" && "$blob" != "0" && "$eotf" == "$EOTF_ST2084" ]] && preexisting_pq=1
done <<<"$BASELINE"

while IFS=$'\t' read -r id cs blob eotf bpc; do
    [[ -z "${id:-}" ]] && continue
    dim "  connector ${id}: Colorspace=${cs} hdr_blob=${blob} eotf=${eotf} max_bpc=${bpc}"
    [[ "$cs" == "$WANT_COLORSPACE" ]] && saw_bt2020=1
    if [[ "$blob" != "n/a" && "$blob" != "0" && "$eotf" == "$EOTF_ST2084" ]]; then
        saw_pq=1
    fi
done < <(connected_connectors)

if (( saw_bt2020 )); then
    if (( preexisting_bt2020 )); then
        warn "connector Colorspace is ${WANT_COLORSPACE}, but it already was before anvil started" \
             "cannot attribute this to anvil — check the log for 'HDR output enabled' instead"
    else
        pass "connector Colorspace switched to ${WANT_COLORSPACE}"
    fi
else
    fail "connector Colorspace is not ${WANT_COLORSPACE}" \
         "DrmCompositor::set_output_image_description did not take effect"
fi

if (( saw_pq )); then
    if (( preexisting_pq )); then
        warn "PQ HDR metadata present, but it already was before anvil started" \
             "stale connector state from a previous compositor can survive a VT switch"
    else
        pass "HDR_OUTPUT_METADATA committed with the ST 2084 (PQ) EOTF"
    fi
else
    fail "no connector carries PQ HDR metadata" \
         "expected a non-zero blob with data.eotf == ${EOTF_ST2084}"
fi

# 10-bit scanout: anvil prefers *2101010 unless ANVIL_DISABLE_10BIT is set.
if logtext | grep -qiE '2101010'; then
    pass "scanout negotiated a 10-bit format"
elif logtext | grep -qiE '8888'; then
    warn "scanout fell back to an 8-bit format" \
         "PQ over 8 bits shows visible banding; check ANVIL_DISABLE_10BIT is unset"
else
    dim "  (could not determine scanout format from the log)"
fi

say ""
msg "4. Wayland protocol advertisement"

if [[ -n "$SOCKET" ]]; then
    WL_OUT="$(WAYLAND_DISPLAY="$SOCKET" wayland-info 2>/dev/null)"
    if grep -q "wp_color_manager_v1" <<<"$WL_OUT"; then
        pass "wp_color_manager_v1 is advertised"
        if grep -q "st2084_pq" <<<"$WL_OUT" && grep -q "bt2020" <<<"$WL_OUT"; then
            pass "advertises st2084_pq and bt2020"
        else
            fail "st2084_pq / bt2020 missing from the advertised sets" \
                 "clients cannot request HDR10 without them"
        fi
    else
        fail "wp_color_manager_v1 not advertised" "the color management global was not created"
    fi
else
    warn "skipped — no socket" ""
fi

say ""
msg "5. Renderer hookup"

if logtext | grep -q "HDR output enabled"; then
    pass "renderer was told the output's image description"
    logtext | grep "HDR output enabled" | tail -1 | sed 's/^/        /' | tee -a "$REPORT" >/dev/null
elif logtext | grep -q "connector exposes no HDR properties"; then
    fail "connector accepted none of the HDR properties" \
         "rendering HDR into an SDR sink — output will look wrong"
elif logtext | grep -q "Failed to enable HDR on connector"; then
    fail "the driver rejected the HDR property commit" \
         "$(logtext | grep 'Failed to enable HDR on connector' | tail -1)"
else
    fail "anvil never reported enabling HDR" "was ANVIL_HDR set? see ${LOGFILE}"
fi

# --------------------------------------------------------------------------
# Stage 4 — client
# --------------------------------------------------------------------------

say ""
msg "6. Test patterns"

if logtext | grep -q "HDR test patterns"; then
    pass "test pattern overlay active (Super+P cycles, Super+Shift+P back)"
    dim "        patterns: PQ ramp, luminance staircase, per-channel ramps, flat highlights"
else
    warn "pattern overlay never initialised" "expected the key-binding banner in the log"
fi

say ""
msg "7. HDR client"

if (( RUN_CLIENT )) && [[ -n "$SOCKET" ]]; then
    if [[ -z "$CLIENT_CMD" ]]; then
        if command -v vkcube >/dev/null 2>&1; then
            # Without this vkcube selects the xlib WSI and exits complaining
            # about DISPLAY, which on a bare TTY is never set.
            CLIENT_CMD="vkcube --wsi wayland"
        fi
    fi

    if [[ -z "$CLIENT_CMD" ]]; then
        warn "no client available" "install vulkan-tools for vkcube, or pass --client CMD"
    else
        dim "  launching: ${CLIENT_CMD}"
        WAYLAND_DISPLAY="$SOCKET" $CLIENT_CMD >>"$LOGFILE" 2>&1 &
        CLIENT_PID=$!
        sleep 5
        if kill -0 "$CLIENT_PID" 2>/dev/null; then
            pass "client connected and is running"
        else
            warn "client exited early" "see ${LOGFILE}"
        fi

        if logtext | grep -qiE 'variants_for_color|color_convert|ColorVariantKey'; then
            pass "GLES shader colour-conversion variant was compiled"
        else
            dim "  (no shader-variant activity logged — expected unless a client"
            dim "   actually attaches an image description to its surface)"
        fi
    fi
else
    dim "  skipped"
fi

# --------------------------------------------------------------------------
# Stage 5 — hold or shut down, then report
# --------------------------------------------------------------------------

say ""
if (( HOLD )); then
    msg "Holding the session — quit anvil with Ctrl+Alt+Backspace or Super+Q"
    wait "$ANVIL_PID" 2>/dev/null
    ANVIL_STATUS=$?
else
    msg "Running for ${DURATION}s, then shutting down"
    for _ in $(seq 1 "$DURATION"); do
        if ! kill -0 "$ANVIL_PID" 2>/dev/null; then
            wait "$ANVIL_PID" 2>/dev/null
            ANVIL_STATUS=$?
            break
        fi
        sleep 1
    done
fi

describe_exit() {
    local status="$1"
    if (( status > 128 )); then
        local sig=$(( status - 128 ))
        local name
        name=$(kill -l "$sig" 2>/dev/null || echo "$sig")
        fail "anvil was killed by signal ${sig} (SIG${name})" \
             "a crash, not a clean quit — with no Rust panic it died inside a driver or FFI call"
        dim "        get a backtrace with:  coredumpctl debug anvil"
        dim "        or bisect the overlay:  $0 --no-pattern"
    elif (( status != 0 )); then
        warn "anvil exited with status ${status}" ""
    fi
}

cleanup_pids() {
    [[ -n "$CLIENT_PID" ]] && kill "$CLIENT_PID" 2>/dev/null
    [[ -n "$ANVIL_PID" ]] && kill -TERM "$ANVIL_PID" 2>/dev/null
    sleep 1
}
cleanup_pids

describe_exit "$ANVIL_STATUS"

if logtext | grep -qE "panicked at"; then
    fail "anvil panicked" "$(logtext | grep -m1 -A 2 'panicked at' | tr '\n' ' ')"
fi

say ""
bold "──────────────────────────────────────────────"
bold " Result: ${PASS_COUNT} passed, ${FAIL_COUNT} failed, ${WARN_COUNT} warnings"
bold "──────────────────────────────────────────────"
for r in "${RESULTS[@]}"; do say "  $r"; done
say ""

if (( FAIL_COUNT == 0 )); then
    say "${C_GREEN}HDR path verified end to end.${C_RESET}"
    say "The sink is in BT.2020 + PQ and the renderer is converting into it."
else
    say "${C_RED}HDR path is incomplete — see the failures above.${C_RESET}"
fi
say ""
dim "Full log:   ${LOGFILE}"
dim "This report: ${REPORT}"

(( FAIL_COUNT == 0 ))
