// YCbCr → RGB matrix coefficients and range-expansion helpers.
//
// H.273 MatrixCoefficients codepoints:
//   1 = BT.709
//   5/6 = BT.601
//   9 = BT.2020 NCL
//
// Matrices assume the input is already range-expanded (full-range values in
// [0, 1] for Y and [-0.5, 0.5] for Cb/Cr). For limited range inputs apply
// `color_range_expand_limited(yuv)` first.
//
// The constants here match the "Rec" family derivations (Y is a linear
// combination of R, G, B with luma coefficients Kr / Kg / Kb; Cb = (B - Y) /
// (2 * (1 - Kb)); Cr = (R - Y) / (2 * (1 - Kr))).

// Limited-range ([16/255, 235/255] for Y, [16/255, 240/255] for CbCr) to
// full-range ([0, 1] for Y, [-0.5, 0.5] for CbCr).
vec3 color_range_expand_limited(vec3 ycbcr) {
    return vec3(
        (ycbcr.x - 16.0 / 255.0) * (255.0 / 219.0),
        (ycbcr.y - 128.0 / 255.0) * (255.0 / 224.0),
        (ycbcr.z - 128.0 / 255.0) * (255.0 / 224.0)
    );
}

// Limited-range RGB ([16/255, 235/255] on all channels) to full range.
vec3 color_range_expand_limited_rgb(vec3 rgb) {
    return (rgb - 16.0 / 255.0) * (255.0 / 219.0);
}

vec3 color_range_expand_full(vec3 ycbcr) {
    // Full range already maps Y to [0, 1]; Cb/Cr come in as [0, 1] centred
    // at 0.5, shift to [-0.5, 0.5].
    return vec3(ycbcr.x, ycbcr.y - 0.5, ycbcr.z - 0.5);
}

// BT.601: Kr = 0.299, Kb = 0.114.
const mat3 COLOR_YCBCR_BT601 = mat3(
    1.0,            1.0,           1.0,
    0.0,           -0.344136,      1.772,
    1.402,         -0.714136,      0.0
);

// BT.709: Kr = 0.2126, Kb = 0.0722.
const mat3 COLOR_YCBCR_BT709 = mat3(
    1.0,            1.0,           1.0,
    0.0,           -0.187324,      1.8556,
    1.5748,        -0.468124,      0.0
);

// BT.2020 NCL: Kr = 0.2627, Kb = 0.0593.
const mat3 COLOR_YCBCR_BT2020 = mat3(
    1.0,            1.0,           1.0,
    0.0,           -0.164553,      1.8814,
    1.4746,        -0.571353,      0.0
);
