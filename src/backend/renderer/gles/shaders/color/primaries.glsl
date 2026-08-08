// Linear-light RGB primary conversion.
//
// The actual 3x3 matrix is computed on the CPU from the source and
// destination primaries and uploaded per draw. This keeps the shader variants
// independent of the exact gamut pair while still letting the identity path
// compile without the extra multiply.

uniform mat3 color_primary_matrix;
