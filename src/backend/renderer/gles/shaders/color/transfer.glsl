// Transfer-function helpers shared by the GLES color pipeline.
//
// All functions operate on `vec3` in `[0, 1]` (or `[0, +inf)` for PQ/HLG
// post-decode, where 1.0 maps to the transfer's reference peak — 10000 cd/m²
// for PQ, 1000 cd/m² for HLG, unless rescaled by LUMINANCE_SCALE).
//
// EOTF functions decode signal (electrical) values to linear-light (optical)
// values. OETF functions do the reverse.
//
// Kept in sync with `crate::utils::color::TransferFunction` (see tests in
// `shaders/color.rs`).

const float PQ_M1 = 0.1593017578125;
const float PQ_M2 = 78.84375;
const float PQ_C1 = 0.8359375;
const float PQ_C2 = 18.8515625;
const float PQ_C3 = 18.6875;

vec3 color_eotf_linear(vec3 v) {
    return v;
}

vec3 color_oetf_linear(vec3 v) {
    return v;
}

vec3 color_eotf_srgb(vec3 v) {
    vec3 low = v / 12.92;
    // Out-of-gamut YCbCr conversions can hand us negative values; pow() of a
    // negative base is undefined and the resulting NaN survives mix() even
    // when the low branch is selected, so clamp the base first.
    vec3 high = pow(max((v + 0.055) / 1.055, vec3(0.0)), vec3(2.4));
    return mix(high, low, step(v, vec3(0.04045)));
}

vec3 color_oetf_srgb(vec3 v) {
    vec3 low = v * 12.92;
    vec3 high = 1.055 * pow(max(v, vec3(0.0)), vec3(1.0 / 2.4)) - 0.055;
    return mix(high, low, step(v, vec3(0.0031308)));
}

vec3 color_eotf_bt1886(vec3 v) {
    return pow(max(v, vec3(0.0)), vec3(2.4));
}

vec3 color_oetf_bt1886(vec3 v) {
    return pow(max(v, vec3(0.0)), vec3(1.0 / 2.4));
}

vec3 color_eotf_gamma22(vec3 v) {
    return pow(max(v, vec3(0.0)), vec3(2.2));
}

vec3 color_oetf_gamma22(vec3 v) {
    return pow(max(v, vec3(0.0)), vec3(1.0 / 2.2));
}

vec3 color_eotf_gamma28(vec3 v) {
    return pow(max(v, vec3(0.0)), vec3(2.8));
}

vec3 color_oetf_gamma28(vec3 v) {
    return pow(max(v, vec3(0.0)), vec3(1.0 / 2.8));
}

vec3 color_eotf_pq(vec3 v) {
    vec3 em2 = pow(max(v, vec3(0.0)), vec3(1.0 / PQ_M2));
    vec3 num = max(em2 - vec3(PQ_C1), vec3(0.0));
    vec3 den = vec3(PQ_C2) - vec3(PQ_C3) * em2;
    return pow(num / den, vec3(1.0 / PQ_M1));
}

vec3 color_oetf_pq(vec3 v) {
    vec3 l = clamp(v, vec3(0.0), vec3(1.0));
    vec3 lm1 = pow(l, vec3(PQ_M1));
    vec3 num = vec3(PQ_C1) + vec3(PQ_C2) * lm1;
    vec3 den = vec3(1.0) + vec3(PQ_C3) * lm1;
    return pow(num / den, vec3(PQ_M2));
}

// HLG (BT.2100-2, ARIB STD-B67).
const float HLG_A = 0.17883277;
const float HLG_B = 0.28466892;   // 1 - 4 * HLG_A.
const float HLG_C = 0.55991073;   // 0.5 - HLG_A * ln(4 * HLG_A).

vec3 color_eotf_hlg(vec3 v) {
    vec3 e = max(v, vec3(0.0));
    vec3 low = e * e / 3.0;
    vec3 high = (exp((e - vec3(HLG_C)) / HLG_A) + vec3(HLG_B)) / 12.0;
    return mix(high, low, step(e, vec3(0.5)));
}

vec3 color_oetf_hlg(vec3 v) {
    vec3 l = max(v, vec3(0.0));
    bvec3 low_branch = lessThanEqual(l, vec3(1.0 / 12.0));
    return vec3(
        low_branch.x ? sqrt(3.0 * l.x) : HLG_A * log(12.0 * l.x - HLG_B) + HLG_C,
        low_branch.y ? sqrt(3.0 * l.y) : HLG_A * log(12.0 * l.y - HLG_B) + HLG_C,
        low_branch.z ? sqrt(3.0 * l.z) : HLG_A * log(12.0 * l.z - HLG_B) + HLG_C
    );
}
