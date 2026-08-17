use std::ops::Mul;

// Re-export the renderer-agnostic color primitives (primaries, transfer
// functions, image descriptions, color transforms, YCbCr encoding + range)
// under the renderer namespace so typical renderer code can `use
// smithay::backend::renderer::color::*;` and find everything in one place.
#[allow(unused_imports)]
pub use crate::utils::color::{
    ColorEncoding, ColorRange, ColorTransform, IdentityStub, ImageDescription, Luminance, MasteringDisplay,
    Primaries, TransferFunction,
};

/// A four-component color representing pre-multiplied RGBA color values
#[derive(Debug, Copy, Clone, Default, PartialEq)]
pub struct Color32F([f32; 4]);

impl Color32F {
    /// Initialize a new [`Color32F`]
    #[inline]
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self([r, g, b, a])
    }
}

impl Color32F {
    /// Transparent color
    pub const TRANSPARENT: Color32F = Color32F::new(0.0, 0.0, 0.0, 0.0);

    /// Solid black color
    pub const BLACK: Color32F = Color32F::new(0f32, 0f32, 0f32, 1f32);
}

impl Color32F {
    /// Red color component
    #[inline]
    pub fn r(&self) -> f32 {
        self.0[0]
    }

    /// Green color component
    #[inline]
    pub fn g(&self) -> f32 {
        self.0[1]
    }

    /// Blue color component
    #[inline]
    pub fn b(&self) -> f32 {
        self.0[2]
    }

    /// Alpha color component
    #[inline]
    pub fn a(&self) -> f32 {
        self.0[3]
    }

    /// Color components
    #[inline]
    pub fn components(self) -> [f32; 4] {
        self.0
    }
}

impl Color32F {
    /// Test if the color represents a opaque color
    #[inline]
    pub fn is_opaque(&self) -> bool {
        self.a() == 1f32
    }

    /// Convert a premultiplied-electrical color between image descriptions.
    ///
    /// This is primarily used for constant-color sources such as Wayland
    /// single-pixel buffers. Texture renderers perform the equivalent work in
    /// their shader pipeline. [`Frame::draw_solid`](super::Frame::draw_solid)
    /// remains the raw, already-output-encoded path.
    pub fn convert_color_space(self, src: ImageDescription, dst: ImageDescription) -> Self {
        if src == dst {
            return self;
        }

        let alpha = self.a();
        let encoded = if alpha > 0.0 {
            [self.r() / alpha, self.g() / alpha, self.b() / alpha]
        } else {
            [0.0; 3]
        };
        let linear = encoded.map(|value| src.transfer_function.to_linear(value));
        let matrix = Primaries::conversion_matrix(&src.primaries, &dst.primaries);
        let linear = [
            matrix[0][0] * linear[0] + matrix[0][1] * linear[1] + matrix[0][2] * linear[2],
            matrix[1][0] * linear[0] + matrix[1][1] * linear[1] + matrix[1][2] * linear[2],
            matrix[2][0] * linear[0] + matrix[2][1] * linear[1] + matrix[2][2] * linear[2],
        ];

        let full_scale_nits = |description: ImageDescription| match description.transfer_function {
            TransferFunction::St2084Pq => 10_000.0,
            TransferFunction::Hlg => 1_000.0,
            _ => description.luminance.map(|l| l.reference).unwrap_or(1.0),
        };
        let dst_scale = full_scale_nits(dst);
        let scale = if dst_scale > 0.0 {
            full_scale_nits(src) / dst_scale
        } else {
            1.0
        };
        let encoded = linear.map(|value| dst.transfer_function.from_linear(value * scale));

        Self::new(encoded[0] * alpha, encoded[1] * alpha, encoded[2] * alpha, alpha)
    }
}

impl From<[f32; 4]> for Color32F {
    #[inline]
    fn from(value: [f32; 4]) -> Self {
        Self(value)
    }
}

impl Mul<f32> for Color32F {
    type Output = Color32F;

    #[inline]
    fn mul(self, rhs: f32) -> Self::Output {
        Self::new(self.r() * rhs, self.g() * rhs, self.b() * rhs, self.a() * rhs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_white_is_reference_white_on_pq_output() {
        let converted = Color32F::new(1.0, 1.0, 1.0, 1.0)
            .convert_color_space(ImageDescription::SRGB, ImageDescription::HDR10);
        let nits = TransferFunction::St2084Pq.to_linear(converted.r()) * 10_000.0;
        assert!((nits - 80.0).abs() < 0.1, "expected 80 nit white, got {nits}");
    }

    #[test]
    fn conversion_preserves_electrical_premultiplication() {
        let opaque = Color32F::new(1.0, 0.5, 0.25, 1.0)
            .convert_color_space(ImageDescription::SRGB, ImageDescription::HDR10);
        let translucent = Color32F::new(0.5, 0.25, 0.125, 0.5)
            .convert_color_space(ImageDescription::SRGB, ImageDescription::HDR10);
        for (actual, expected) in translucent.components()[..3]
            .iter()
            .zip(opaque.components()[..3].iter().map(|value| value * 0.5))
        {
            assert!((actual - expected).abs() < 1e-6);
        }
    }
}
