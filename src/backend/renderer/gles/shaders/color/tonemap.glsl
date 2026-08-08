// ITU-R BT.2390 EETF — maps content mastered brighter than the display onto what the
// display can actually show, instead of letting the PQ encoder clip it.
//
// The curve is defined on the PQ-encoded signal, not on linear light, so this runs after
// the destination OETF. Below the knee it is the identity, so content already inside the
// display's range is untouched; above it a Hermite spline rolls off to the display peak.
//
// color_tonemap = (source peak, display peak, display black), all PQ-encoded.
// A source peak at or below the display peak disables the curve entirely.

float color_tonemap_hermite(float t, float ks, float max_lum) {
    float t2 = t * t;
    float t3 = t2 * t;
    return (2.0 * t3 - 3.0 * t2 + 1.0) * ks
         + (t3 - 2.0 * t2 + t) * (1.0 - ks)
         + (-2.0 * t3 + 3.0 * t2) * max_lum;
}

float color_tonemap_channel(float e, float src_max, float dst_max, float dst_min) {
    // Normalise into the source's range.
    float range = max(src_max, 1e-6);
    float e1 = clamp(e / range, 0.0, 1.0);
    float max_lum = clamp(dst_max / range, 0.0, 1.0);
    float min_lum = clamp(dst_min / range, 0.0, 1.0);

    // Knee start. With max_lum >= 2/3 the knee sits at or past 1.0 and nothing is rolled off.
    float ks = 1.5 * max_lum - 0.5;

    float e2 = e1 <= ks ? e1 : color_tonemap_hermite((e1 - ks) / max(1.0 - ks, 1e-6), ks, max_lum);

    // Lift blacks to the display's floor without crushing the toe.
    float inv = 1.0 - e2;
    float e3 = e2 + min_lum * inv * inv * inv * inv;

    return clamp(e3 * range, 0.0, 1.0);
}

vec3 color_tonemap_bt2390(vec3 pq, vec3 params) {
    float src_max = params.x;
    float dst_max = params.y;
    float dst_min = params.z;

    // Nothing to do when the content already fits the display.
    if (src_max <= dst_max) {
        return pq;
    }

    return vec3(
        color_tonemap_channel(pq.r, src_max, dst_max, dst_min),
        color_tonemap_channel(pq.g, src_max, dst_max, dst_min),
        color_tonemap_channel(pq.b, src_max, dst_max, dst_min)
    );
}
