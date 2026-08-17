pub mod color;
mod implicit;

use std::collections::HashMap;
use std::fmt::Write;

pub use implicit::*;

// define constants
/// No alpha shader define
pub const NO_ALPHA: &str = "NO_ALPHA";
/// External texture shader define
pub const EXTERNAL: &str = "EXTERNAL";
/// Debug flags shader define
pub const DEBUG_FLAGS: &str = "DEBUG_FLAGS";

use super::*;

/// Compiles a shader variant.
///
/// # Safety
///
/// You must call this only when it is safe to compile shaders with GL.
pub unsafe fn compile_shader(
    gl: &ffi::Gles2,
    variant: ffi::types::GLuint,
    src: &str,
) -> Result<ffi::types::GLuint, GlesError> {
    let shader = gl.CreateShader(variant);
    if shader == 0 {
        return Err(GlesError::CreateShaderObject);
    }

    gl.ShaderSource(
        shader,
        1,
        &src.as_ptr() as *const *const u8 as *const *const ffi::types::GLchar,
        &(src.len() as i32) as *const _,
    );
    gl.CompileShader(shader);

    let mut status = ffi::FALSE as i32;
    gl.GetShaderiv(shader, ffi::COMPILE_STATUS, &mut status as *mut _);
    if status == ffi::FALSE as i32 {
        let mut max_len = 0;
        gl.GetShaderiv(shader, ffi::INFO_LOG_LENGTH, &mut max_len as *mut _);

        let mut error = Vec::with_capacity(max_len as usize);
        let mut len = 0;
        gl.GetShaderInfoLog(
            shader,
            max_len as _,
            &mut len as *mut _,
            error.as_mut_ptr() as *mut _,
        );
        error.set_len(len as usize);

        error!(
            "[GL] {}",
            std::str::from_utf8(&error).unwrap_or("<Error Message no utf8>")
        );

        gl.DeleteShader(shader);
        return Err(GlesError::ShaderCompileError);
    }

    Ok(shader)
}

/// Compiles and links a shader program.
///
/// # Safety
///
/// You must call this only when it is safe to compile and link shaders with GL.
pub unsafe fn link_program(
    gl: &ffi::Gles2,
    vert_src: &str,
    frag_src: &str,
) -> Result<ffi::types::GLuint, GlesError> {
    let vert = compile_shader(gl, ffi::VERTEX_SHADER, vert_src)?;
    let frag = compile_shader(gl, ffi::FRAGMENT_SHADER, frag_src)?;
    let program = gl.CreateProgram();
    gl.AttachShader(program, vert);
    gl.AttachShader(program, frag);
    gl.LinkProgram(program);
    gl.DetachShader(program, vert);
    gl.DetachShader(program, frag);
    gl.DeleteShader(vert);
    gl.DeleteShader(frag);

    let mut status = ffi::FALSE as i32;
    gl.GetProgramiv(program, ffi::LINK_STATUS, &mut status as *mut _);
    if status == ffi::FALSE as i32 {
        let mut max_len = 0;
        gl.GetProgramiv(program, ffi::INFO_LOG_LENGTH, &mut max_len as *mut _);

        let mut error = Vec::with_capacity(max_len as usize);
        let mut len = 0;
        gl.GetProgramInfoLog(
            program,
            max_len as _,
            &mut len as *mut _,
            error.as_mut_ptr() as *mut _,
        );
        error.set_len(len as usize);

        error!(
            "[GL] {}",
            std::str::from_utf8(&error).unwrap_or("<Error Message no utf8>")
        );

        gl.DeleteProgram(program);
        return Err(GlesError::ProgramLinkError);
    }

    Ok(program)
}

/// Build the full fragment-shader source for a given define set, optionally
/// injecting the color helper snippets when `COLOR_CONVERT` is active.
///
/// Separate from `compile_tex_variant` so callers can inspect the generated
/// source in tests without needing a GL context.
pub(super) fn build_tex_shader_source(src: &str, defines: &[&str]) -> String {
    let preamble = defines.iter().fold(String::new(), |mut shader, define| {
        let _ = writeln!(&mut shader, "#define {define}");
        shader
    });
    let mut shader = src.replace("//_DEFINES_", &preamble);
    if defines.contains(&"COLOR_CONVERT") {
        shader = shader.replace("//_COLOR_HELPERS_", &shaders::color::all_color_helpers_glsl());
    }
    shader
}

/// Compile one [`GlesTexProgramVariant`] (normal + debug programs) from a
/// fragment-shader source and a set of `#define` lines.
///
/// # Safety
///
/// Must be called on a thread with a current GL context; `gl` must refer to
/// the same context throughout.
unsafe fn compile_tex_variant(
    gl: &ffi::Gles2,
    src: &str,
    defines: &[&str],
    additional_uniforms: &[UniformName<'_>],
) -> Result<GlesTexProgramVariant, GlesError> {
    let shader = build_tex_shader_source(src, defines);
    let mut debug_defines: Vec<&str> = defines.to_vec();
    debug_defines.push(shaders::DEBUG_FLAGS);
    let debug_shader = build_tex_shader_source(src, &debug_defines);

    let program = unsafe { link_program(gl, shaders::VERTEX_SHADER, &shader)? };
    let debug_program = unsafe { link_program(gl, shaders::VERTEX_SHADER, &debug_shader)? };

    let vert = c"vert";
    let vert_position = c"vert_position";
    let tex = c"tex";
    let matrix = c"matrix";
    let tex_matrix = c"tex_matrix";
    let alpha = c"alpha";
    let tint = c"tint";
    let color_luminance_scale = c"color_luminance_scale";
    let color_tonemap = c"color_tonemap";
    let color_primary_matrix = c"color_primary_matrix";

    let lookup_additional = |prog: ffi::types::GLuint| -> HashMap<String, UniformDesc> {
        additional_uniforms
            .iter()
            .map(|uniform| {
                let name = CString::new(uniform.name.as_bytes()).expect("Interior null in name");
                let location =
                    unsafe { gl.GetUniformLocation(prog, name.as_ptr() as *const ffi::types::GLchar) };
                (
                    uniform.name.clone().into_owned(),
                    UniformDesc {
                        location,
                        type_: uniform.type_,
                    },
                )
            })
            .collect()
    };

    Ok(GlesTexProgramVariant {
        normal: GlesTexProgramInternal {
            program,
            uniform_tex: unsafe { gl.GetUniformLocation(program, tex.as_ptr() as *const ffi::types::GLchar) },
            uniform_matrix: unsafe {
                gl.GetUniformLocation(program, matrix.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_tex_matrix: unsafe {
                gl.GetUniformLocation(program, tex_matrix.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_alpha: unsafe {
                gl.GetUniformLocation(program, alpha.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_color_luminance_scale: unsafe {
                gl.GetUniformLocation(program, color_luminance_scale.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_color_tonemap: unsafe {
                gl.GetUniformLocation(program, color_tonemap.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_color_primary_matrix: unsafe {
                gl.GetUniformLocation(program, color_primary_matrix.as_ptr() as *const ffi::types::GLchar)
            },
            attrib_vert: unsafe { gl.GetAttribLocation(program, vert.as_ptr() as *const ffi::types::GLchar) },
            attrib_vert_position: unsafe {
                gl.GetAttribLocation(program, vert_position.as_ptr() as *const ffi::types::GLchar)
            },
            additional_uniforms: lookup_additional(program),
        },
        debug: GlesTexProgramInternal {
            program: debug_program,
            uniform_tex: unsafe {
                gl.GetUniformLocation(debug_program, tex.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_matrix: unsafe {
                gl.GetUniformLocation(debug_program, matrix.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_tex_matrix: unsafe {
                gl.GetUniformLocation(debug_program, tex_matrix.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_alpha: unsafe {
                gl.GetUniformLocation(debug_program, alpha.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_color_luminance_scale: unsafe {
                gl.GetUniformLocation(
                    debug_program,
                    color_luminance_scale.as_ptr() as *const ffi::types::GLchar,
                )
            },
            uniform_color_tonemap: unsafe {
                gl.GetUniformLocation(debug_program, color_tonemap.as_ptr() as *const ffi::types::GLchar)
            },
            uniform_color_primary_matrix: unsafe {
                gl.GetUniformLocation(
                    debug_program,
                    color_primary_matrix.as_ptr() as *const ffi::types::GLchar,
                )
            },
            attrib_vert: unsafe {
                gl.GetAttribLocation(debug_program, vert.as_ptr() as *const ffi::types::GLchar)
            },
            attrib_vert_position: unsafe {
                gl.GetAttribLocation(debug_program, vert_position.as_ptr() as *const ffi::types::GLchar)
            },
            additional_uniforms: lookup_additional(debug_program),
        },
        uniform_tint: unsafe {
            gl.GetUniformLocation(debug_program, tint.as_ptr() as *const ffi::types::GLchar)
        },
    })
}

/// The three base define-sets compiled into every texture program (including
/// lazy color variants): default / `NO_ALPHA` / `EXTERNAL`.
pub(super) const TEX_BASE_DEFINES: [&[&str]; 3] = [&[], &[shaders::NO_ALPHA], &[shaders::EXTERNAL]];

pub(super) unsafe fn texture_program(
    gl: &ffi::Gles2,
    src: &str,
    additional_uniforms: &[UniformName<'_>],
    destruction_callback_sender: Sender<CleanupResource>,
) -> Result<GlesTexProgram, GlesError> {
    let variants = Arc::new([
        unsafe { compile_tex_variant(gl, src, TEX_BASE_DEFINES[0], additional_uniforms)? },
        unsafe { compile_tex_variant(gl, src, TEX_BASE_DEFINES[1], additional_uniforms)? },
        unsafe { compile_tex_variant(gl, src, TEX_BASE_DEFINES[2], additional_uniforms)? },
    ]);

    let additional_uniforms = additional_uniforms
        .iter()
        .map(|u| UniformName {
            name: std::borrow::Cow::Owned(u.name.clone().into_owned()),
            type_: u.type_,
        })
        .collect();

    Ok(GlesTexProgram(Arc::new(GlesTexProgramInner {
        variants,
        destruction_callback_sender,
        color_variants: std::sync::Mutex::new(HashMap::new()),
        src: src.to_string(),
        additional_uniforms,
    })))
}

/// Compile the three base variants for a non-identity color key, injecting
/// the color helper snippets and the extra `#define`s from the key.
///
/// # Safety
///
/// Same as [`compile_tex_variant`]: must be called on a thread with a
/// current GL context.
pub(super) unsafe fn compile_color_variants(
    gl: &ffi::Gles2,
    src: &str,
    additional_uniforms: &[UniformName<'_>],
    key: shaders::color::ColorVariantKey,
) -> Result<[GlesTexProgramVariant; 3], GlesError> {
    let extra = key.defines();
    fn combine<'a>(base: &'a [&'a str], extra: &'a [&'a str]) -> Vec<&'a str> {
        let mut v = Vec::with_capacity(base.len() + extra.len());
        v.extend_from_slice(base);
        v.extend_from_slice(extra);
        v
    }
    Ok([
        unsafe {
            compile_tex_variant(
                gl,
                src,
                &combine(TEX_BASE_DEFINES[0], &extra),
                additional_uniforms,
            )?
        },
        unsafe {
            compile_tex_variant(
                gl,
                src,
                &combine(TEX_BASE_DEFINES[1], &extra),
                additional_uniforms,
            )?
        },
        unsafe {
            compile_tex_variant(
                gl,
                src,
                &combine(TEX_BASE_DEFINES[2], &extra),
                additional_uniforms,
            )?
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use shaders::color::{ColorVariantKey, PrimaryConvert, TfKind, YcbcrKind};

    const TEMPLATE: &str = "#version 100
//_DEFINES_
#if defined(COLOR_CONVERT)
uniform float color_luminance_scale;
//_COLOR_HELPERS_
#endif
void main() {}
";

    #[test]
    fn build_tex_shader_source_preserves_template_when_no_defines() {
        let out = build_tex_shader_source(TEMPLATE, &[]);
        // No defines -> the //_DEFINES_ placeholder is replaced with an empty
        // string, but the template is otherwise unchanged.
        assert!(out.starts_with("#version 100"));
        assert!(!out.contains("//_DEFINES_"));
        // `//_COLOR_HELPERS_` is only replaced when COLOR_CONVERT is in the
        // defines list.
        assert!(out.contains("//_COLOR_HELPERS_"));
        assert!(!out.contains("color_eotf_pq"));
    }

    #[test]
    fn build_tex_shader_source_injects_color_helpers_under_color_convert() {
        let out = build_tex_shader_source(TEMPLATE, &["COLOR_CONVERT", "SRC_TF_PQ", "DST_TF_SRGB"]);
        assert!(out.contains("#define COLOR_CONVERT"));
        assert!(out.contains("#define SRC_TF_PQ"));
        assert!(out.contains("#define DST_TF_SRGB"));
        assert!(!out.contains("//_DEFINES_"));
        // Color helper snippets should be injected.
        assert!(!out.contains("//_COLOR_HELPERS_"));
        assert!(out.contains("color_eotf_pq"));
        assert!(out.contains("uniform mat3 color_primary_matrix"));
        assert!(out.contains("COLOR_YCBCR_BT2020"));
    }

    #[test]
    fn build_tex_shader_source_for_color_variant_key_matches_defines() {
        let key = ColorVariantKey {
            src_tf: TfKind::Pq,
            dst_tf: TfKind::Srgb,
            primary_convert: PrimaryConvert::Matrix,
            ycbcr: YcbcrKind::None,
            range: crate::utils::color::ColorRange::Full,
            force_color_convert: false,
            tone_map: false,
        };
        let defines = key.defines();
        let out = build_tex_shader_source(TEMPLATE, &defines);
        for define in &defines {
            assert!(
                out.contains(&format!("#define {define}")),
                "missing `{define}` in shader source:\n{out}"
            );
        }
    }
}

pub(super) unsafe fn solid_program(gl: &ffi::Gles2) -> Result<GlesSolidProgram, GlesError> {
    let program = link_program(gl, shaders::VERTEX_SHADER_SOLID, shaders::FRAGMENT_SHADER_SOLID)?;

    let matrix = c"matrix";
    let color = c"color";
    let vert = c"vert";
    let position = c"position";

    Ok(GlesSolidProgram {
        program,
        uniform_matrix: gl.GetUniformLocation(program, matrix.as_ptr() as *const ffi::types::GLchar),
        uniform_color: gl.GetUniformLocation(program, color.as_ptr() as *const ffi::types::GLchar),
        attrib_vert: gl.GetAttribLocation(program, vert.as_ptr() as *const ffi::types::GLchar),
        attrib_position: gl.GetAttribLocation(program, position.as_ptr() as *const ffi::types::GLchar),
    })
}
