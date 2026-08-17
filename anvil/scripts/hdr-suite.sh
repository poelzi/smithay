#!/usr/bin/env bash
# On-hardware HDR test suite for anvil: color mapping, HDR<->SDR transitions,
# and output transforms, verified against real KMS state and real GPU output.
#
# Run this from a text VT (Ctrl-Alt-F3), NOT from inside a graphical session —
# anvil's udev backend needs exclusive DRM master and seat access:
#
#   nix develop -c ./anvil/scripts/hdr-suite.sh
#
# The suite launches anvil with a control FIFO (see anvil/src/hdr_ci.rs) and
# drives it through a scripted sequence:
#
#   1. startup      — KMS connector state (Colorspace, HDR metadata, bpc)
#   2. color        — pixel verification in HDR: solids, textures, and the
#                     clear color rendered through the real GPU pipeline and
#                     compared against the CPU color-math reference
#   3. transitions  — SDR -> HDR -> SDR cycles, KMS + pixels checked each step
#   4. profiles     — different monitor profiles (HDR10, HDR10@1000nits,
#                     P3+PQ) applied at runtime and re-verified
#   5. transforms   — all eight output transforms, orientation markers and
#                     color checks re-verified under each
#   6. scaling      — integer and fractional output scales, plus a combined
#                     rotation + fractional-scale case
#   7. patterns     — every test pattern displayed (crash check)
#   8. shutdown     — clean quit through the control channel
#
# Every `HDRCI check=...` line anvil logs becomes a PASS/FAIL entry in the
# report, so a color regression names the exact probe color and transform.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
DEBUG_BUILD=0
ANVIL_BIN=""

SKIP_BUILD=0
TRANSITION_CYCLES=3
DO_TRANSFORMS=1
MAX_RUNTIME=600
STAMP="$(date +%Y%m%d-%H%M%S)"
LOGFILE="/tmp/anvil-hdr-suite-${STAMP}.log"
REPORT="/tmp/anvil-hdr-suite-report-${STAMP}.txt"
FIFO="/tmp/anvil-hdr-suite-${STAMP}.fifo"

readonly EOTF_ST2084=2
readonly WANT_COLORSPACE="BT2020_RGB"

C_RESET='\033[0m'; C_BOLD='\033[1m'; C_GREEN='\033[32m'
C_YELLOW='\033[33m'; C_RED='\033[31m'; C_BLUE='\033[34m'; C_DIM='\033[2m'

PASS_COUNT=0
FAIL_COUNT=0
WARN_COUNT=0
RESULTS=()

say()  { printf '%b\n' "$*" | tee -a "$REPORT"; }
msg()  { say "${C_BLUE}==>${C_RESET} $*"; }
bold() { say "${C_BOLD}$*${C_RESET}"; }
dim()  { say "${C_DIM}$*${C_RESET}"; }

pass() {
    PASS_COUNT=$((PASS_COUNT+1)); RESULTS+=("PASS  $1")
    say "  ${C_GREEN}PASS${C_RESET}  $1"
}
fail() {
    FAIL_COUNT=$((FAIL_COUNT+1)); RESULTS+=("FAIL  $1")
    say "  ${C_RED}FAIL${C_RESET}  $1"
    [[ -n "${2:-}" ]] && dim "        $2"
}
warn() {
    WARN_COUNT=$((WARN_COUNT+1)); RESULTS+=("WARN  $1")
    say "  ${C_YELLOW}WARN${C_RESET}  $1"
    [[ -n "${2:-}" ]] && dim "        $2"
}

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

  --cycles N       HDR<->SDR transition cycles (default ${TRANSITION_CYCLES})
  --no-transforms  Skip the output-transform matrix
  --max-runtime N  Hard watchdog: kill anvil after N seconds (default ${MAX_RUNTIME})
  --debug          Build and run the debug binary
  --skip-build     Use the existing binary
  --report FILE    Write the report here (default ${REPORT})
  -h, --help       This message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --cycles) TRANSITION_CYCLES="$2"; shift 2 ;;
        --no-transforms) DO_TRANSFORMS=0; shift ;;
        --max-runtime) MAX_RUNTIME="$2"; shift 2 ;;
        --debug) DEBUG_BUILD=1; shift ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        --report) REPORT="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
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
WATCHDOG_PID=""
ANVIL_STATUS=0

cleanup() {
    local rc=$?
    [[ -n "$WATCHDOG_PID" ]] && kill "$WATCHDOG_PID" 2>/dev/null || true
    if [[ -n "$ANVIL_PID" ]] && kill -0 "$ANVIL_PID" 2>/dev/null; then
        kill -TERM "$ANVIL_PID" 2>/dev/null || true
        for _ in $(seq 1 20); do
            kill -0 "$ANVIL_PID" 2>/dev/null || break
            sleep 0.25
        done
        kill -KILL "$ANVIL_PID" 2>/dev/null || true
        wait "$ANVIL_PID" 2>/dev/null || true
    fi
    rm -f "$FIFO"
    if [[ -t 1 ]]; then
        command -v stty >/dev/null && stty sane 2>/dev/null || true
        printf '\033[?25h'
    fi
    return $rc
}
trap cleanup EXIT INT TERM

# --------------------------------------------------------------------------
# Log and DRM helpers
# --------------------------------------------------------------------------

logtext() { sed -e 's/\x1b\[[0-9;]*m//g' "$LOGFILE" 2>/dev/null; }

# All waits are position-based: mark the current log length, then only match
# lines appended after the mark, so a stale line from an earlier step can
# never satisfy a later wait.
LOG_MARK=0
log_mark()  { LOG_MARK="$(logtext | wc -l)"; }
log_since() { logtext | tail -n "+$((LOG_MARK + 1))"; }

wait_since() {
    local pat="$1" timeout="${2:-20}" i
    for (( i = 0; i < timeout * 4; i++ )); do
        log_since | grep -qE "$pat" && return 0
        kill -0 "$ANVIL_PID" 2>/dev/null || return 1
        sleep 0.25
    done
    return 1
}

DRM_JSON=""
snapshot_drm() { DRM_JSON="$(drm_info -j 2>/dev/null)"; [[ -n "$DRM_JSON" ]]; }

connected_connectors() {
    jq -r '
      to_entries[] | .value.connectors[]?
      | select(.status == 1)
      | . as $c
      | ($c.properties.Colorspace // null) as $cs
      | ($c.properties.HDR_OUTPUT_METADATA // null) as $hdr
      | [
          ($c.id | tostring),
          (if $cs == null then "n/a"
           else (($cs.spec // []) | map(select(.value == $cs.value)) | .[0].name // "unknown")
           end),
          (if $hdr == null then "n/a" else ($hdr.raw_value | tostring) end),
          (if $hdr == null or $hdr.data == null then "n/a" else ($hdr.data.eotf | tostring) end)
        ] | @tsv' <<<"$DRM_JSON" 2>/dev/null
}

# expect_kms hdr|sdr <tag> — assert the connector state matches the mode.
expect_kms() {
    local mode="$1" tag="$2"
    snapshot_drm || { warn "kms/${tag}: drm_info failed" ""; return; }
    local saw_bt2020=0 saw_pq=0
    while IFS=$'\t' read -r id cs blob eotf; do
        [[ -z "${id:-}" ]] && continue
        [[ "$cs" == "$WANT_COLORSPACE" ]] && saw_bt2020=1
        [[ "$blob" != "n/a" && "$blob" != "0" && "$eotf" == "$EOTF_ST2084" ]] && saw_pq=1
    done < <(connected_connectors)

    if [[ "$mode" == hdr ]]; then
        if (( saw_bt2020 && saw_pq )); then
            pass "kms/${tag}: connector in ${WANT_COLORSPACE} with PQ metadata"
        else
            fail "kms/${tag}: expected HDR connector state" \
                 "bt2020=${saw_bt2020} pq=${saw_pq}"
        fi
    else
        if (( ! saw_bt2020 && ! saw_pq )); then
            pass "kms/${tag}: connector back in SDR (no BT2020/PQ state)"
        else
            fail "kms/${tag}: expected SDR connector state" \
                 "bt2020=${saw_bt2020} pq=${saw_pq} — HDR state leaked across the transition"
        fi
    fi
}

# --------------------------------------------------------------------------
# Control channel
# --------------------------------------------------------------------------

ci_send() {
    # Writing to a FIFO with no reader would block forever; anvil opens the
    # read end at startup and reopens it after every batch, but guard anyway.
    if ! timeout 5 bash -c "printf '%s\n' \"$1\" > '$FIFO'"; then
        fail "control channel write timed out: $1" "is anvil still alive?"
        return 1
    fi
}

# ci_apply <command> <applied-pattern> — send a command and wait for anvil to
# acknowledge it in the log.
ci_apply() {
    log_mark
    ci_send "$1" || return 1
    if wait_since "$2" 15; then
        return 0
    fi
    fail "no acknowledgement for '$1'" "expected log pattern: $2"
    return 1
}

# ci_verify <tag> — run the pixel battery and turn every HDRCI check line
# into a suite result.
ci_verify() {
    local tag="$1"
    log_mark
    ci_send "verify" || return 1
    if ! wait_since "HDRCI verify-done" 60; then
        fail "verify/${tag}: timed out waiting for the verification battery"
        return 1
    fi

    local checks fails summary
    checks="$(log_since | grep -E 'HDRCI check=' || true)"
    fails="$(grep -c 'result=FAIL' <<<"$checks" 2>/dev/null || echo 0)"
    summary="$(log_since | grep -E 'HDRCI verify-done' | tail -1 | sed 's/.*HDRCI //')"

    if [[ -z "$checks" ]]; then
        fail "verify/${tag}: battery produced no checks" "$summary"
        return 1
    fi

    if (( fails == 0 )); then
        pass "verify/${tag}: $(grep -c 'result=PASS' <<<"$checks") pixel checks (${summary})"
    else
        fail "verify/${tag}: ${fails} pixel checks failed (${summary})"
        grep 'result=FAIL' <<<"$checks" | sed 's/^.*HDRCI /        /' | tee -a "$REPORT"
    fi
}

# --------------------------------------------------------------------------
# Preflight + launch
# --------------------------------------------------------------------------

: > "$REPORT"
bold "anvil HDR hardware suite — ${STAMP}"
dim  "report: ${REPORT}"
dim  "log:    ${LOGFILE}"
say ""

msg "Preflight"

if [[ -n "${WAYLAND_DISPLAY:-}" || -n "${DISPLAY:-}" ]]; then
    fail "running inside a graphical session" \
         "switch to a text VT (Ctrl-Alt-F3), log in, and re-run there"
    exit 1
fi
pass "not inside a graphical session"

missing_tools=()
for t in drm_info jq timeout; do
    command -v "$t" >/dev/null 2>&1 || missing_tools+=("$t")
done
if (( ${#missing_tools[@]} > 0 )); then
    fail "missing tools: ${missing_tools[*]}" "run inside the dev shell: nix develop -c $0"
    exit 1
fi
pass "required tools present"

if (( ! SKIP_BUILD )); then
    msg "Building anvil ($( ((DEBUG_BUILD)) && echo debug || echo release ))"
    if cargo "${CARGO_BUILD_ARGS[@]}" >>"$LOGFILE" 2>&1; then
        pass "anvil built"
    else
        fail "build failed" "see ${LOGFILE}"
        exit 1
    fi
fi
[[ -x "$ANVIL_BIN" ]] || { fail "anvil binary not found at ${ANVIL_BIN}"; exit 1; }

snapshot_drm || { fail "drm_info returned nothing" "no DRM access?"; exit 1; }
hdr_capable=0
while IFS=$'\t' read -r id cs blob eotf; do
    [[ -z "${id:-}" ]] && continue
    dim "  connector ${id}: Colorspace=${cs} hdr_blob=${blob} eotf=${eotf}"
    [[ "$blob" != "n/a" ]] && hdr_capable=1
done < <(connected_connectors)
if (( hdr_capable )); then
    pass "a connected connector exposes HDR_OUTPUT_METADATA"
else
    fail "no connected connector exposes HDR_OUTPUT_METADATA" "the suite would be meaningless"
    exit 1
fi

mkfifo "$FIFO" || { fail "cannot create control fifo ${FIFO}"; exit 1; }
say ""

msg "Launching anvil (HDR on, control channel active)"
ANVIL_HDR=1 \
ANVIL_HDR_CI_FIFO="$FIFO" \
RUST_BACKTRACE=1 \
NO_COLOR=1 \
RUST_LOG='anvil=info,smithay::backend::drm=info,smithay::wayland::color_management=info' \
    "$ANVIL_BIN" --tty-udev >>"$LOGFILE" 2>&1 &
ANVIL_PID=$!

(
    sleep "$MAX_RUNTIME"
    kill -TERM "$ANVIL_PID" 2>/dev/null
    sleep 5
    kill -KILL "$ANVIL_PID" 2>/dev/null
) &
WATCHDOG_PID=$!
dim "  watchdog armed: ${MAX_RUNTIME}s"

log_mark
if ! wait_since "HDRCI control channel" 30; then
    fail "anvil did not start the control channel" "last log lines:"
    tail -n 25 "$LOGFILE" | tee -a "$REPORT"
    exit 1
fi
if ! wait_since "HDR output enabled|connector exposes no HDR|Failed to enable HDR" 30; then
    warn "timed out waiting for output setup" "results below may be premature"
fi
sleep 2
pass "anvil is running with the control channel"

# --------------------------------------------------------------------------
# 1. Startup KMS state
# --------------------------------------------------------------------------

say ""
msg "1. Startup KMS state (HDR)"
expect_kms hdr "startup"

# --------------------------------------------------------------------------
# 2. Color mapping in HDR
# --------------------------------------------------------------------------

say ""
msg "2. Color mapping (HDR)"
ci_verify "hdr-initial"

# --------------------------------------------------------------------------
# 3. SDR -> HDR -> SDR transitions
# --------------------------------------------------------------------------

say ""
msg "3. SDR -> HDR -> SDR transitions (${TRANSITION_CYCLES} cycles)"
# Enter SDR first so every cycle exercises the full SDR -> HDR -> SDR round
# trip, ending back where it started.
for (( cycle = 1; cycle <= TRANSITION_CYCLES; cycle++ )); do
    if ci_apply "hdr off" "HDRCI applied hdr=false"; then
        # The KMS commit rides the next frame; give it a moment to land.
        sleep 1
        expect_kms sdr "cycle${cycle}-sdr"
        ci_verify "sdr-cycle${cycle}"
    fi
    if ci_apply "hdr on" "HDRCI applied hdr=true"; then
        sleep 1
        expect_kms hdr "cycle${cycle}-hdr"
        ci_verify "hdr-cycle${cycle}"
    fi
    if ci_apply "hdr off" "HDRCI applied hdr=false"; then
        sleep 1
        expect_kms sdr "cycle${cycle}-sdr-again"
        ci_verify "sdr-again-cycle${cycle}"
    fi
done
ci_apply "hdr on" "HDRCI applied hdr=true" >/dev/null || true
sleep 1

# --------------------------------------------------------------------------
# 4. Monitor profiles
# --------------------------------------------------------------------------

say ""
msg "4. Monitor profiles (description changes at runtime)"
# hdr10-1000 changes the HDR metadata (1000 cd/m² mastering peak), hdr-p3
# changes the primaries and therefore the conversion matrix and the connector
# Colorspace value. Drivers that reject a profile fall back to SDR cleanly —
# the pixel battery always verifies against the description actually applied.
for p in hdr10-1000 hdr-p3 srgb hdr10; do
    if ci_apply "profile $p" "HDRCI applied profile=${p}"; then
        sleep 1
        if ! kill -0 "$ANVIL_PID" 2>/dev/null; then
            fail "anvil died applying profile ${p}"
            break
        fi
        case "$p" in
            hdr10|hdr10-1000) expect_kms hdr "profile-${p}" ;;
            srgb)             expect_kms sdr "profile-${p}" ;;
            *) ;; # hdr-p3: driver acceptance varies; the pixel checks decide
        esac
        ci_verify "profile-${p}"
    fi
done

# --------------------------------------------------------------------------
# 5. Output transforms
# --------------------------------------------------------------------------

if (( DO_TRANSFORMS )); then
    say ""
    msg "5. Output transforms (orientation + color under rotation/flip)"
    for t in normal 90 180 270 flipped flipped-90 flipped-180 flipped-270; do
        if ci_apply "transform $t" "HDRCI applied transform="; then
            sleep 1
            if kill -0 "$ANVIL_PID" 2>/dev/null; then
                ci_verify "transform-${t}"
            else
                fail "anvil died applying transform ${t}"
                break
            fi
        fi
    done
    ci_apply "transform normal" "HDRCI applied transform=" >/dev/null || true
    sleep 1
fi

# --------------------------------------------------------------------------
# 6. Output scaling (integer, fractional, and combined with rotation)
# --------------------------------------------------------------------------

say ""
msg "6. Output scaling"
for s in 2 1.5 1.25; do
    if ci_apply "scale $s" "HDRCI applied scale="; then
        sleep 1
        ci_verify "scale-${s}"
    fi
done
if (( DO_TRANSFORMS )); then
    # Rotation and fractional scale together, the layout most likely to expose
    # rounding disagreements between element placement and sampling.
    if ci_apply "transform 90" "HDRCI applied transform=" && ci_apply "scale 1.5" "HDRCI applied scale="; then
        sleep 1
        ci_verify "transform-90-scale-1.5"
    fi
    ci_apply "transform normal" "HDRCI applied transform=" >/dev/null || true
fi
ci_apply "scale 1" "HDRCI applied scale=" >/dev/null || true
sleep 1

# --------------------------------------------------------------------------
# 7. Patterns (crash check)
# --------------------------------------------------------------------------

say ""
msg "7. Test patterns"
pattern_ok=1
for p in pq-ramp staircase color-ramps highlights conversion-check orientation off; do
    if ! ci_apply "pattern $p" "HDRCI applied pattern=${p}"; then
        pattern_ok=0
        continue
    fi
    sleep 1
    if ! kill -0 "$ANVIL_PID" 2>/dev/null; then
        fail "anvil died displaying pattern ${p}"
        pattern_ok=0
        break
    fi
done
(( pattern_ok )) && pass "all patterns displayed without a crash"

# --------------------------------------------------------------------------
# 6. Shutdown + report
# --------------------------------------------------------------------------

say ""
msg "8. Shutdown"
ci_send "quit" || true
for _ in $(seq 1 40); do
    kill -0 "$ANVIL_PID" 2>/dev/null || break
    sleep 0.25
done
if kill -0 "$ANVIL_PID" 2>/dev/null; then
    fail "anvil did not quit on request" "killing it"
else
    wait "$ANVIL_PID" 2>/dev/null
    ANVIL_STATUS=$?
    if (( ANVIL_STATUS == 0 )); then
        pass "clean shutdown"
    elif (( ANVIL_STATUS > 128 )); then
        fail "anvil was killed by signal $((ANVIL_STATUS - 128))" "coredumpctl debug anvil"
    else
        warn "anvil exited with status ${ANVIL_STATUS}"
    fi
fi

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
    say "${C_GREEN}Color mapping, transitions, and transforms verified on hardware.${C_RESET}"
else
    say "${C_RED}The suite found problems — see the failures above.${C_RESET}"
fi
dim "Full log:    ${LOGFILE}"
dim "This report: ${REPORT}"

(( FAIL_COUNT == 0 ))
