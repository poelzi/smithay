#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

#if defined(COLOR_CONVERT)
uniform float color_luminance_scale;
#if defined(TONE_MAP)
uniform vec3 color_tonemap;
#endif
//_COLOR_HELPERS_
#endif

void main() {
    vec4 color = texture2D(tex, v_coords);

#if defined(COLOR_CONVERT)
    // Wayland's premultiplied-electrical mode multiplies RGB after the source
    // transfer function. Nonlinear decoding must operate on straight signal
    // values, otherwise translucent edges become too dark. Convert back to
    // destination-electrical premultiplication before blending.
    #if !defined(NO_ALPHA)
        float source_alpha = color.a;
        color.rgb = source_alpha > 0.0 ? color.rgb / source_alpha : vec3(0.0);
    #endif

    // YCbCr -> RGB (optional). The `color_range_expand_*` helpers handle both
    // limited and full quantization range.
    #if defined(YCBCR_BT601) || defined(YCBCR_BT709) || defined(YCBCR_BT2020)
        #if defined(RANGE_LIMITED)
            vec3 yuv_expanded = color_range_expand_limited(color.rgb);
        #else
            vec3 yuv_expanded = color_range_expand_full(color.rgb);
        #endif
        #if defined(YCBCR_BT601)
            color.rgb = COLOR_YCBCR_BT601 * yuv_expanded;
        #elif defined(YCBCR_BT709)
            color.rgb = COLOR_YCBCR_BT709 * yuv_expanded;
        #else
            color.rgb = COLOR_YCBCR_BT2020 * yuv_expanded;
        #endif
    #elif defined(RANGE_LIMITED)
        // Limited-range RGB: expand [16/255, 235/255] to [0, 1] on all channels.
        color.rgb = color_range_expand_limited_rgb(color.rgb);
    #endif

    // EOTF: signal -> linear light.
    #if defined(SRC_TF_SRGB)
        color.rgb = color_eotf_srgb(color.rgb);
    #elif defined(SRC_TF_BT1886)
        color.rgb = color_eotf_bt1886(color.rgb);
    #elif defined(SRC_TF_GAMMA22)
        color.rgb = color_eotf_gamma22(color.rgb);
    #elif defined(SRC_TF_GAMMA28)
        color.rgb = color_eotf_gamma28(color.rgb);
    #elif defined(SRC_TF_PQ)
        color.rgb = color_eotf_pq(color.rgb);
    #elif defined(SRC_TF_HLG)
        color.rgb = color_eotf_hlg(color.rgb);
    #endif
    // SRC_TF_LINEAR (or unset) is a no-op: values are already linear.

    // Primary-space conversion (linear light).
    #if defined(PRIMARY_MATRIX)
        color.rgb = color_primary_matrix * color.rgb;
    #endif

    #if defined(TONE_MAP)
        // BT.2390 is defined on a PQ signal. Run it in that domain while
        // values still use PQ's absolute 10,000 cd/m² normalization, then
        // return to linear light before destination scaling and encoding.
        color.rgb = color_eotf_pq(color_tonemap_bt2390(color_oetf_pq(color.rgb), color_tonemap));
    #endif

    // Luminance scale between source and destination reference white.
    color.rgb *= color_luminance_scale;

    // OETF: linear light -> signal.
    #if defined(DST_TF_SRGB)
        color.rgb = color_oetf_srgb(color.rgb);
    #elif defined(DST_TF_BT1886)
        color.rgb = color_oetf_bt1886(color.rgb);
    #elif defined(DST_TF_GAMMA22)
        color.rgb = color_oetf_gamma22(color.rgb);
    #elif defined(DST_TF_GAMMA28)
        color.rgb = color_oetf_gamma28(color.rgb);
    #elif defined(DST_TF_PQ)
        color.rgb = color_oetf_pq(color.rgb);
    #elif defined(DST_TF_HLG)
        color.rgb = color_oetf_hlg(color.rgb);
    #endif

    #if !defined(NO_ALPHA)
        color.rgb *= source_alpha;
    #endif

#endif  // COLOR_CONVERT

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
