//! GL 资源：mpv 渲染目标（FBO + 纹理）与屏幕 quad 合成。
//!
//! 所有对象仅在 GL 上下文 current 的线程创建/使用/销毁；
//! 析构必须经 [`VideoTarget::delete`] / [`VideoBlit::delete`] 显式执行
//! （glow 句柄没有 Drop），生命周期由 `MpvPlayer` 管理。

use crate::error::PlayerError;
use glow::HasContext;

/// mpv 渲染目标：颜色附件纹理 + FBO。
pub(crate) struct VideoTarget {
    pub fbo: glow::Framebuffer,
    pub texture: glow::Texture,
    pub size: (i32, i32),
}

impl VideoTarget {
    pub fn create(gl: &glow::Context, w: i32, h: i32) -> Result<Self, PlayerError> {
        unsafe {
            let texture = gl
                .create_texture()
                .map_err(|e| PlayerError::GlInit(format!("创建纹理失败: {e}")))?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w,
                h,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );

            let fbo = match gl.create_framebuffer() {
                Ok(fbo) => fbo,
                Err(error) => {
                    gl.delete_texture(texture);
                    return Err(PlayerError::GlInit(format!("创建 FBO 失败: {error}")));
                }
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            if status != glow::FRAMEBUFFER_COMPLETE {
                gl.delete_framebuffer(fbo);
                gl.delete_texture(texture);
                return Err(PlayerError::GlInit(format!("FBO 不完整: {status:#x}")));
            }
            Ok(Self {
                fbo,
                texture,
                size: (w, h),
            })
        }
    }

    /// 显式删除 GL 对象（GL current 线程）。
    pub fn delete(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_framebuffer(self.fbo);
            gl.delete_texture(self.texture);
        }
    }
}

/// 屏幕 quad：把视频纹理按指定矩形画到当前帧缓冲。
pub(crate) struct VideoBlit {
    program: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    u_offset: glow::UniformLocation,
    u_scale: glow::UniformLocation,
    u_tex: glow::UniformLocation,
}

#[rustfmt::skip]
const QUAD_VERTS: [f32; 24] = [
    // pos(x,y)   uv(u,v)   —— mpv flip=false 时纹理 v=0 为画面顶部（纹理行序朝向），
    // 屏幕顶部 (NDC +1) 采样 v=0、屏幕底部 (NDC -1) 采样 v=1，画面才正立
    -1.0, -1.0, 0.0, 1.0,
     1.0, -1.0, 1.0, 1.0,
     1.0,  1.0, 1.0, 0.0,
    -1.0, -1.0, 0.0, 1.0,
     1.0,  1.0, 1.0, 0.0,
    -1.0,  1.0, 0.0, 0.0,
];

const VERT_SRC: &str = r#"#version 130
in vec2 a_pos;
in vec2 a_uv;
out vec2 v_uv;
uniform vec2 u_offset;
uniform vec2 u_scale;
void main() {
    v_uv = a_uv;
    gl_Position = vec4(u_offset + a_pos * u_scale, 0.0, 1.0);
}
"#;

const FRAG_SRC: &str = r#"#version 130
uniform sampler2D u_tex;
in vec2 v_uv;
out vec4 o_color;
void main() {
    o_color = texture(u_tex, v_uv);
}
"#;

impl VideoBlit {
    pub fn new(gl: &glow::Context) -> Result<Self, PlayerError> {
        unsafe {
            let program = gl
                .create_program()
                .map_err(|e| PlayerError::GlInit(format!("创建 program 失败: {e}")))?;
            let vshader = match Self::compile(gl, glow::VERTEX_SHADER, VERT_SRC) {
                Ok(shader) => shader,
                Err(error) => {
                    gl.delete_program(program);
                    return Err(error);
                }
            };
            let fshader = match Self::compile(gl, glow::FRAGMENT_SHADER, FRAG_SRC) {
                Ok(shader) => shader,
                Err(error) => {
                    gl.delete_shader(vshader);
                    gl.delete_program(program);
                    return Err(error);
                }
            };
            gl.attach_shader(program, vshader);
            gl.attach_shader(program, fshader);
            gl.bind_attrib_location(program, 0, "a_pos");
            gl.bind_attrib_location(program, 1, "a_uv");
            gl.link_program(program);
            gl.delete_shader(vshader);
            gl.delete_shader(fshader);
            if !gl.get_program_link_status(program) {
                let log = gl.get_program_info_log(program);
                gl.delete_program(program);
                return Err(PlayerError::GlInit(format!("链接 program 失败: {log}")));
            }
            let (u_offset, u_scale, u_tex) = match (
                gl.get_uniform_location(program, "u_offset"),
                gl.get_uniform_location(program, "u_scale"),
                gl.get_uniform_location(program, "u_tex"),
            ) {
                (Some(offset), Some(scale), Some(tex)) => (offset, scale, tex),
                _ => {
                    gl.delete_program(program);
                    return Err(PlayerError::GlInit("找不到必要的 shader uniform".into()));
                }
            };

            let vao = match gl.create_vertex_array() {
                Ok(vao) => vao,
                Err(error) => {
                    gl.delete_program(program);
                    return Err(PlayerError::GlInit(format!("创建 VAO 失败: {error}")));
                }
            };
            let vbo = match gl.create_buffer() {
                Ok(vbo) => vbo,
                Err(error) => {
                    gl.delete_vertex_array(vao);
                    gl.delete_program(program);
                    return Err(PlayerError::GlInit(format!("创建 VBO 失败: {error}")));
                }
            };
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            // [f32] 为 POD、对齐 4，按字节视图上传是标准做法（只读、长度一致）；
            // 已处于外层 unsafe 块内。
            let vert_bytes: &[u8] = std::slice::from_raw_parts(
                QUAD_VERTS.as_ptr() as *const u8,
                QUAD_VERTS.len() * std::mem::size_of::<f32>(),
            );
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vert_bytes, glow::STATIC_DRAW);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 16, 0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 16, 8);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_vertex_array(None);

            Ok(Self {
                program,
                vao,
                vbo,
                u_offset,
                u_scale,
                u_tex,
            })
        }
    }

    fn compile(gl: &glow::Context, kind: u32, src: &str) -> Result<glow::Shader, PlayerError> {
        unsafe {
            let shader = gl
                .create_shader(kind)
                .map_err(|e| PlayerError::GlInit(format!("创建 shader 失败: {e}")))?;
            gl.shader_source(shader, src);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let log = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                return Err(PlayerError::GlInit(format!("编译 shader 失败: {log}")));
            }
            Ok(shader)
        }
    }

    /// 把 `texture` 画到当前帧缓冲的 `rect_px` 矩形（GL 坐标，左下原点）。
    pub fn draw(
        &self,
        gl: &glow::Context,
        texture: &glow::Texture,
        rect_px: [f32; 4],
        fb_size: [f32; 2],
    ) -> Result<(), PlayerError> {
        unsafe {
            let prev_blend = gl.is_enabled(glow::BLEND);
            gl.disable(glow::BLEND);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
            gl.use_program(Some(self.program));

            let fbw = fb_size[0].max(1.0);
            let fbh = fb_size[1].max(1.0);
            let offset_x = (2.0 * rect_px[0] + rect_px[2]) / fbw - 1.0;
            let offset_y = (2.0 * rect_px[1] + rect_px[3]) / fbh - 1.0;
            gl.uniform_2_f32(Some(&self.u_offset), offset_x, offset_y);
            gl.uniform_2_f32(Some(&self.u_scale), rect_px[2] / fbw, rect_px[3] / fbh);
            gl.uniform_1_i32(Some(&self.u_tex), 0);

            gl.bind_vertex_array(Some(self.vao));
            gl.draw_arrays(glow::TRIANGLES, 0, 6);
            gl.bind_vertex_array(None);

            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            if prev_blend {
                gl.enable(glow::BLEND);
            }
        }
        Ok(())
    }

    /// 显式删除 GL 对象（GL current 线程）。
    pub fn delete(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_buffer(self.vbo);
            gl.delete_program(self.program);
        }
    }
}
