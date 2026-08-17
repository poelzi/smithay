/// OpenGL Shaders
use crate::backend::renderer::gles::*;
use std::collections::HashMap;
use std::sync::Mutex;

use super::color::ColorVariantKey;

pub(in super::super) const VERTEX_SHADER: &str = include_str!("./texture.vert");
pub(in super::super) const FRAGMENT_SHADER: &str = include_str!("./texture.frag");

pub(in super::super) const VERTEX_SHADER_SOLID: &str = include_str!("./solid.vert");
pub(in super::super) const FRAGMENT_SHADER_SOLID: &str = include_str!("./solid.frag");

#[derive(Debug)]
pub(in super::super) struct GlesTexProgramInternal {
    pub(in super::super) program: ffi::types::GLuint,
    pub(in super::super) uniform_tex: ffi::types::GLint,
    pub(in super::super) uniform_tex_matrix: ffi::types::GLint,
    pub(in super::super) uniform_matrix: ffi::types::GLint,
    pub(in super::super) uniform_alpha: ffi::types::GLint,
    // Color-conversion uniforms. `-1` (and silently ignored by GL) for
    // identity variants whose shader source doesn't declare them.
    pub(in super::super) uniform_color_luminance_scale: ffi::types::GLint,
    pub(in super::super) uniform_color_tonemap: ffi::types::GLint,
    pub(in super::super) uniform_color_primary_matrix: ffi::types::GLint,
    pub(in super::super) attrib_vert: ffi::types::GLint,
    pub(in super::super) attrib_vert_position: ffi::types::GLint,
    pub(in super::super) additional_uniforms: HashMap<String, UniformDesc>,
}

#[derive(Debug)]
pub(in super::super) struct GlesTexProgramVariant {
    pub(in super::super) normal: GlesTexProgramInternal,
    pub(in super::super) debug: GlesTexProgramInternal,

    // debug flags
    pub(in super::super) uniform_tint: ffi::types::GLint,
}

/// Gles texture shader
///
/// The program can be used with the same [`GlesRenderer`] it was created with, or one using a
/// shared [`EGLContext`].
#[derive(Debug, Clone)]
pub struct GlesTexProgram(pub(in super::super) Arc<GlesTexProgramInner>);

#[derive(Debug)]
pub(in super::super) struct GlesTexProgramInner {
    /// Identity (no color conversion) variants, compiled eagerly at program
    /// creation time. Shared via `Arc` so the non-identity path can be a
    /// uniform `Arc<[...; 3]>` return type.
    pub(in super::super) variants: Arc<[GlesTexProgramVariant; 3]>,
    pub(super) destruction_callback_sender: Sender<CleanupResource>,

    // Phase 4b: lazy per-color-variant cache. When `render_texture_from_to`
    // requires a non-identity conversion, a new set of three variants is
    // compiled on demand (one per base_defines tuple: default / NO_ALPHA /
    // EXTERNAL) and cached here, keyed on the color parameters.
    pub(super) color_variants: Mutex<HashMap<ColorVariantKey, Arc<[GlesTexProgramVariant; 3]>>>,
    /// The shader source string; needed for lazy compile of color variants.
    pub(super) src: String,
    /// The additional uniforms requested at program creation; re-applied to
    /// every lazily compiled color variant.
    pub(super) additional_uniforms: Vec<UniformName<'static>>,
}

impl GlesTexProgram {
    /// Retrieve (or lazily compile) the set of three base variants for a
    /// given color conversion key.
    ///
    /// Returns an `Arc` to the variants array, so the caller can drop the
    /// internal cache mutex immediately and hold a stable reference through
    /// the draw call. For an identity key this is a cheap `Arc::clone` of
    /// the eager variants.
    ///
    /// # Safety
    ///
    /// If compilation is required, `gl` must refer to the same GL context
    /// the program was originally compiled on.
    pub(in super::super) unsafe fn variants_for_color(
        &self,
        gl: &ffi::Gles2,
        key: super::color::ColorVariantKey,
    ) -> Result<Arc<[GlesTexProgramVariant; 3]>, GlesError> {
        if key.is_identity() {
            return Ok(self.0.variants.clone());
        }
        let mut cache = self.0.color_variants.lock().unwrap();
        if let Some(v) = cache.get(&key) {
            return Ok(v.clone());
        }
        let variants =
            unsafe { super::compile_color_variants(gl, &self.0.src, &self.0.additional_uniforms, key)? };
        let arc = Arc::new(variants);
        cache.insert(key, arc.clone());
        Ok(arc)
    }

    /// Number of lazily compiled color variants currently cached.
    ///
    /// Exposed for tests and introspection; not called on the hot path.
    pub fn color_variant_count(&self) -> usize {
        self.0.color_variants.lock().map(|c| c.len()).unwrap_or(0)
    }
}

/// Pick the right variant out of a set of three (default / NO_ALPHA / EXTERNAL)
/// given a texture format + alpha presence.
pub(in super::super) fn variant_for_format_in(
    variants: &[GlesTexProgramVariant; 3],
    format: Option<ffi::types::GLenum>,
    has_alpha: bool,
) -> &GlesTexProgramVariant {
    match format {
        Some(ffi::BGRA_EXT) | Some(ffi::RGBA) | Some(ffi::RGBA8) | Some(ffi::RGB10_A2)
        | Some(ffi::RGBA16F) => {
            if has_alpha {
                &variants[0]
            } else {
                &variants[1]
            }
        }
        None => &variants[2],
        _ => panic!("Unknown texture type"),
    }
}

impl Drop for GlesTexProgramInner {
    fn drop(&mut self) {
        // Only send cleanup if we hold the last reference. Otherwise other
        // clones of `GlesTexProgram` share the same Arc and will handle
        // cleanup when they're dropped.
        if let Some(variants) = Arc::get_mut(&mut self.variants) {
            for variant in variants.iter() {
                let _ = self
                    .destruction_callback_sender
                    .send(CleanupResource::Program(variant.normal.program));
                let _ = self
                    .destruction_callback_sender
                    .send(CleanupResource::Program(variant.debug.program));
            }
        }
        if let Ok(mut cache) = self.color_variants.lock() {
            for (_, mut variants_arc) in cache.drain() {
                if let Some(variants) = Arc::get_mut(&mut variants_arc) {
                    for variant in variants.iter() {
                        let _ = self
                            .destruction_callback_sender
                            .send(CleanupResource::Program(variant.normal.program));
                        let _ = self
                            .destruction_callback_sender
                            .send(CleanupResource::Program(variant.debug.program));
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(in super::super) struct GlesSolidProgram {
    pub(in super::super) program: ffi::types::GLuint,
    pub(in super::super) uniform_matrix: ffi::types::GLint,
    pub(in super::super) uniform_color: ffi::types::GLint,
    pub(in super::super) attrib_vert: ffi::types::GLint,
    pub(in super::super) attrib_position: ffi::types::GLint,
}

/// Gles pixel shader
///
/// The program can be used with the same [`GlesRenderer`] it was created with, or one using a
/// shared [`EGLContext`].
#[derive(Debug, Clone)]
pub struct GlesPixelProgram(pub(in super::super) Arc<GlesPixelProgramInner>);

#[derive(Debug)]
pub(in super::super) struct GlesPixelProgramInner {
    pub(in super::super) normal: GlesPixelProgramInternal,
    pub(in super::super) debug: GlesPixelProgramInternal,
    pub(in super::super) destruction_callback_sender: Sender<CleanupResource>,

    // debug flags
    pub(in super::super) uniform_tint: ffi::types::GLint,
}

#[derive(Debug)]
pub(in super::super) struct GlesPixelProgramInternal {
    pub(in super::super) program: ffi::types::GLuint,
    pub(in super::super) uniform_matrix: ffi::types::GLint,
    pub(in super::super) uniform_tex_matrix: ffi::types::GLint,
    pub(in super::super) uniform_size: ffi::types::GLint,
    pub(in super::super) uniform_alpha: ffi::types::GLint,
    pub(in super::super) attrib_vert: ffi::types::GLint,
    pub(in super::super) attrib_position: ffi::types::GLint,
    pub(in super::super) additional_uniforms: HashMap<String, UniformDesc>,
}

impl Drop for GlesPixelProgramInner {
    fn drop(&mut self) {
        let _ = self
            .destruction_callback_sender
            .send(CleanupResource::Program(self.normal.program));
        let _ = self
            .destruction_callback_sender
            .send(CleanupResource::Program(self.debug.program));
    }
}
