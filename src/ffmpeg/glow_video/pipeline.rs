//! GL textures, shader pipeline, and scoped restoration of host GL state.

use super::UploadedFrame;
use crate::ffmpeg::video_frame::YuvFrame;
use anyhow::{anyhow, bail, ensure, Result};
use egui_glow::glow::{self, HasContext as _};

pub(super) struct PlaneTextures {
    names: [glow::Texture; 3],
    pub(super) sizes: [[i32; 2]; 3],
}

impl PlaneTextures {
    pub(super) unsafe fn new(gl: &glow::Context) -> Result<Self> {
        let mut names = [None; 3];
        for name in &mut names {
            match unsafe { gl.create_texture() } {
                Ok(texture) => *name = Some(texture),
                Err(error) => {
                    for texture in names.into_iter().flatten() {
                        unsafe { gl.delete_texture(texture) };
                    }
                    bail!("Creating a Glow video plane texture: {error}");
                }
            }
        }
        Ok(Self {
            names: names.map(Option::unwrap),
            sizes: [[0; 2]; 3],
        })
    }

    pub(super) unsafe fn upload(
        &mut self,
        gl: &glow::Context,
        frame: &YuvFrame,
        limit: u32,
    ) -> Result<()> {
        let planes = [frame.plane(0), frame.plane(1), frame.plane(2)];
        let luma = &planes[0];
        let chroma_size = [
            luma.width / 2 + luma.width % 2,
            luma.height / 2 + luma.height % 2,
        ];
        for (i, plane) in planes.iter().enumerate() {
            ensure!(
                plane.width > 0 && plane.height > 0 && plane.stride >= plane.width,
                "Invalid dimensions or stride for YUV plane {i}"
            );
            ensure!(
                plane.width as u32 <= limit && plane.height as u32 <= limit,
                "YUV plane {i} exceeds GL_MAX_TEXTURE_SIZE ({limit})"
            );
            ensure!(
                i == 0 || [plane.width, plane.height] == chroma_size,
                "Unexpected YUV420 chroma extent for plane {i}"
            );
            let required = (plane.height as usize - 1)
                .checked_mul(plane.stride as usize)
                .and_then(|offset| offset.checked_add(plane.width as usize));
            ensure!(
                required.is_some_and(|size| size <= plane.bytes.len()),
                "Not enough backing bytes for YUV plane {i}"
            );
        }

        unsafe {
            let _unpack = Unpack::for_client_slices(gl);
            for (i, plane) in planes.iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.names[i]));
                if self.sizes[i] != [plane.width, plane.height] {
                    if self.sizes[i] == [0; 2] {
                        for (param, value) in [
                            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                        ] {
                            gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
                        }
                    }
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::R8 as i32,
                        plane.width,
                        plane.height,
                        0,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(None),
                    );
                    self.sizes[i] = [plane.width, plane.height];
                }
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, plane.stride);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    plane.width,
                    plane.height,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(plane.bytes)),
                );
            }
        }
        Ok(())
    }

    pub(super) unsafe fn bind(&self, gl: &glow::Context) {
        for (i, &texture) in self.names.iter().enumerate() {
            unsafe {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            }
        }
    }

    pub(super) unsafe fn delete(self, gl: &glow::Context) {
        for texture in self.names {
            unsafe { gl.delete_texture(texture) };
        }
    }
}

// Two-dimensional one-byte pixels do not use UNPACK_IMAGE_HEIGHT, SKIP_IMAGES,
// SWAP_BYTES or LSB_FIRST. Avoid changing those (or any pack state).
const UNPACK_PARAMS: [u32; 4] = [
    glow::UNPACK_ALIGNMENT,
    glow::UNPACK_ROW_LENGTH,
    glow::UNPACK_SKIP_PIXELS,
    glow::UNPACK_SKIP_ROWS,
];

struct Unpack<'a> {
    gl: &'a glow::Context,
    values: [i32; 4],
    buffer: Option<glow::Buffer>,
}

impl<'a> Unpack<'a> {
    unsafe fn for_client_slices(gl: &'a glow::Context) -> Self {
        unsafe {
            let state = Self {
                gl,
                values: UNPACK_PARAMS.map(|param| gl.get_parameter_i32(param)),
                buffer: gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING),
            };
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
            gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
            state
        }
    }
}

impl Drop for Unpack<'_> {
    fn drop(&mut self) {
        unsafe {
            for (param, value) in UNPACK_PARAMS.into_iter().zip(self.values) {
                self.gl.pixel_store_i32(param, value);
            }
            self.gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, self.buffer);
        }
    }
}

pub(super) struct TextureBindings<'a> {
    gl: &'a glow::Context,
    active: u32,
    textures: [Option<glow::Texture>; 3],
    samplers: [Option<glow::Sampler>; 3],
}

impl<'a> TextureBindings<'a> {
    pub(super) unsafe fn save(gl: &'a glow::Context, sampler_objects: bool) -> Self {
        unsafe {
            let mut state = Self {
                gl,
                active: gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32,
                textures: [None; 3],
                samplers: [None; 3],
            };
            for i in 0..3 {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                state.textures[i] = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
                if sampler_objects {
                    state.samplers[i] = gl.get_parameter_sampler(glow::SAMPLER_BINDING);
                    if state.samplers[i].is_some() {
                        gl.bind_sampler(i as u32, None);
                    }
                }
            }
            state
        }
    }
}

impl Drop for TextureBindings<'_> {
    fn drop(&mut self) {
        unsafe {
            for i in 0..3 {
                self.gl.active_texture(glow::TEXTURE0 + i as u32);
                self.gl.bind_texture(glow::TEXTURE_2D, self.textures[i]);
                if self.samplers[i].is_some() {
                    self.gl.bind_sampler(i as u32, self.samplers[i]);
                }
            }
            self.gl.active_texture(self.active);
        }
    }
}

pub(super) struct DrawBindings<'a> {
    gl: &'a glow::Context,
    program: Option<glow::Program>,
    vao: Option<glow::VertexArray>,
}

impl<'a> DrawBindings<'a> {
    pub(super) unsafe fn save(gl: &'a glow::Context) -> Self {
        unsafe {
            Self {
                gl,
                program: gl.get_parameter_program(glow::CURRENT_PROGRAM),
                vao: gl.get_parameter_vertex_array(glow::VERTEX_ARRAY_BINDING),
            }
        }
    }
}

impl Drop for DrawBindings<'_> {
    fn drop(&mut self) {
        unsafe {
            self.gl.use_program(self.program);
            self.gl.bind_vertex_array(self.vao);
        }
    }
}

pub(super) struct Pipeline {
    program: glow::Program,
    vao: glow::VertexArray,
    uv: glow::UniformLocation,
    luma_size: glow::UniformLocation,
    chroma_size: glow::UniformLocation,
    chroma_offset: glow::UniformLocation,
    rgb: [glow::UniformLocation; 3],
}

impl Pipeline {
    pub(super) unsafe fn new(gl: &glow::Context) -> Result<Self> {
        unsafe {
            let vs = compile_shader(gl, glow::VERTEX_SHADER, VERTEX_SHADER, "vertex")?;
            let fs = compile_shader(gl, glow::FRAGMENT_SHADER, FRAGMENT_SHADER, "fragment");
            let program = fs.and_then(|fs| {
                let result = link_program(gl, vs, fs);
                gl.delete_shader(fs);
                result
            });
            gl.delete_shader(vs);
            let program = program?;
            let result = Self::from_program(gl, program);
            if result.is_err() {
                gl.delete_program(program);
            }
            result
        }
    }

    unsafe fn from_program(gl: &glow::Context, program: glow::Program) -> Result<Self> {
        unsafe {
            let loc = |name| {
                gl.get_uniform_location(program, name)
                    .ok_or_else(|| anyhow!("Missing GLSL video uniform `{name}`"))
            };
            let uv = loc("uv_transform")?;
            let luma_size = loc("luma_size")?;
            let chroma_size = loc("chroma_size")?;
            let chroma_offset = loc("chroma_offset")?;
            let rgb = [loc("rgb_r")?, loc("rgb_g")?, loc("rgb_b")?];
            let samplers = [loc("plane_y")?, loc("plane_u")?, loc("plane_v")?];
            let previous = gl.get_parameter_program(glow::CURRENT_PROGRAM);
            gl.use_program(Some(program));
            for (i, loc) in samplers.iter().enumerate() {
                gl.uniform_1_i32(Some(loc), i as i32);
            }
            gl.use_program(previous);
            check_gl(gl, "setting up the GLSL video program")?;
            let vao = gl
                .create_vertex_array()
                .map_err(|error| anyhow!("Creating the video VAO: {error}"))?;
            if let Err(error) = check_gl(gl, "creating the video VAO") {
                gl.delete_vertex_array(vao);
                return Err(error);
            }
            Ok(Self {
                program,
                vao,
                uv,
                luma_size,
                chroma_size,
                chroma_offset,
                rgb,
            })
        }
    }

    pub(super) unsafe fn prepare_draw(
        &self,
        gl: &glow::Context,
        uv: [f32; 4],
        frame: &UploadedFrame,
        textures: &PlaneTextures,
    ) {
        unsafe {
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.uniform_4_f32_slice(Some(&self.uv), &uv);
            let [width, height] = textures.sizes[0];
            gl.uniform_2_f32(Some(&self.luma_size), width as f32, height as f32);
            let [width, height] = textures.sizes[1];
            gl.uniform_2_f32(Some(&self.chroma_size), width as f32, height as f32);
            gl.uniform_2_f32_slice(Some(&self.chroma_offset), &frame.chroma_offset);
            for (loc, coefficients) in self.rgb.iter().zip(&frame.coefficients) {
                gl.uniform_4_f32_slice(Some(loc), coefficients);
            }
        }
    }

    pub(super) unsafe fn delete(self, gl: &glow::Context) {
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_program(self.program);
        }
    }
}

unsafe fn compile_shader(
    gl: &glow::Context,
    kind: u32,
    source: &str,
    name: &str,
) -> Result<glow::Shader> {
    unsafe {
        let shader = gl
            .create_shader(kind)
            .map_err(|err| anyhow!("Creating the video {name} shader: {err}"))?;
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            bail!("GLSL 150 video {name} shader compilation failed: {log}");
        }
        Ok(shader)
    }
}

unsafe fn link_program(
    gl: &glow::Context,
    vs: glow::Shader,
    fs: glow::Shader,
) -> Result<glow::Program> {
    unsafe {
        let program = gl
            .create_program()
            .map_err(|err| anyhow!("Creating the video program: {err}"))?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.detach_shader(program, vs);
        gl.detach_shader(program, fs);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            bail!("GLSL 150 video program link failed: {log}");
        }
        Ok(program)
    }
}

pub(super) unsafe fn check_gl(gl: &glow::Context, stage: &str) -> Result<()> {
    let error = unsafe { gl.get_error() };
    ensure!(
        error == glow::NO_ERROR,
        "OpenGL error 0x{error:04x} while {stage}"
    );
    Ok(())
}

const VERTEX_SHADER: &str = r#"#version 150
uniform vec4 uv_transform;
out vec2 uv;

void main() {
    // One oversized triangle, no vertex buffers. FFmpeg row zero is at the top.
    vec2 p = vec2(gl_VertexID == 1 ? 2.0 : 0.0, gl_VertexID == 2 ? 2.0 : 0.0);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
    uv = uv_transform.xy + vec2(p.x, 1.0 - p.y) * uv_transform.zw;
}
"#;

const FRAGMENT_SHADER: &str = r#"#version 150
uniform sampler2D plane_y;
uniform sampler2D plane_u;
uniform sampler2D plane_v;
uniform vec2 luma_size;
uniform vec2 chroma_size;
uniform vec2 chroma_offset;
uniform vec4 rgb_r;
uniform vec4 rgb_g;
uniform vec4 rgb_b;
in vec2 uv;
out vec4 color;

void main() {
    vec2 luma_center = uv * luma_size - vec2(0.5);
    vec2 chroma_uv = ((luma_center - chroma_offset) * 0.5 + vec2(0.5)) / chroma_size;
    vec4 yuv = vec4(texture(plane_y, uv).r, texture(plane_u, chroma_uv).r,
                    texture(plane_v, chroma_uv).r, 1.0);
    vec3 rgb = vec3(dot(rgb_r, yuv), dot(rgb_g, yuv), dot(rgb_b, yuv));
    color = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
"#;
