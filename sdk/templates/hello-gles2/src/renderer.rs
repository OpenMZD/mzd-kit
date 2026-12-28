// SPDX-License-Identifier: GPL-3.0-or-later
//! OpenGL ES 2.0 / macOS CGL shader pipeline and optional Linux DMABUF video overlay for `hello-gles2`.

use core::ffi::{c_char, c_float, c_int, c_uint, c_void};
use mzd_display::{DisplayError, DrmMasterControl, GlDisplay};
use mzd_protocol::MzdStateShm;
use std::ffi::CString;
use std::ptr;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

/// Cross-platform GLSL ES 1.00 / OpenGL 2.1 CGL vertex shader (passes `mzd-check glsl`).
const QUAD_VERT: &str = r#"
attribute vec2 aPos;
attribute vec2 aUv;
varying vec2 vUv;

void main() {
    vUv = aUv;
    gl_Position = vec4(aPos, 0.0, 1.0);
}
"#;

/// Cross-platform GLSL ES 1.00 / OpenGL 2.1 CGL fragment shader (passes `mzd-check glsl`).
/// Guard `precision` qualifiers with `#ifdef GL_ES` so the same source runs on macOS CGL & GC2000.
const DASH_FRAG: &str = r#"
#ifdef GL_ES
precision mediump float;
#endif

varying vec2 vUv;
uniform float uTime;
uniform float uNight;
uniform float uVolFrac;

void main() {
    vec3 dayTop = vec3(0.08, 0.14, 0.24);
    vec3 dayBot = vec3(0.03, 0.06, 0.11);
    vec3 nightTop = vec3(0.02, 0.04, 0.07);
    vec3 nightBot = vec3(0.01, 0.01, 0.02);
    vec3 bg = mix(mix(dayBot, dayTop, vUv.y), mix(nightBot, nightTop, vUv.y), uNight);

    float wave = 0.5 + 0.5 * sin(vUv.x * 6.28318 + uTime * 1.8);
    vec3 accent = mix(vec3(0.95, 0.62, 0.16), vec3(0.24, 0.58, 0.92), uNight);
    float band = smoothstep(0.02, 0.18, 0.18 - abs(vUv.y - (0.38 + 0.12 * wave)));
    float barMask = step(0.10, vUv.x) * step(vUv.x, 0.10 + 0.80 * uVolFrac)
                  * step(0.10, vUv.y) * step(vUv.y, 0.16);
    vec3 col = bg + accent * (0.32 * band) + accent * (0.78 * barMask);
    gl_FragColor = vec4(col, 1.0);
}
"#;

const GL_ARRAY_BUFFER: c_uint = 0x8892;
const GL_STATIC_DRAW: c_uint = 0x88E4;
const GL_FLOAT: c_uint = 0x1406;
const GL_TRIANGLE_STRIP: c_uint = 0x0005;
const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
const GL_VERTEX_SHADER: c_uint = 0x8B31;
const GL_COMPILE_STATUS: c_uint = 0x8B81;
const GL_LINK_STATUS: c_uint = 0x8B82;
const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
#[cfg(target_os = "linux")]
const GL_TEXTURE0: c_uint = 0x84C0;

#[derive(Clone, Copy)]
struct GlProcs {
    viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    clear_color: unsafe extern "C" fn(c_float, c_float, c_float, c_float),
    clear: unsafe extern "C" fn(c_uint),
    create_shader: unsafe extern "C" fn(c_uint) -> c_uint,
    shader_source: unsafe extern "C" fn(c_uint, c_int, *const *const c_char, *const c_int),
    compile_shader: unsafe extern "C" fn(c_uint),
    get_shaderiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_shader_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_shader: unsafe extern "C" fn(c_uint),
    create_program: unsafe extern "C" fn() -> c_uint,
    attach_shader: unsafe extern "C" fn(c_uint, c_uint),
    bind_attrib_location: unsafe extern "C" fn(c_uint, c_uint, *const c_char),
    link_program: unsafe extern "C" fn(c_uint),
    get_programiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_program_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_program: unsafe extern "C" fn(c_uint),
    use_program: unsafe extern "C" fn(c_uint),
    get_uniform_location: unsafe extern "C" fn(c_uint, *const c_char) -> c_int,
    uniform1f: unsafe extern "C" fn(c_int, c_float),
    #[cfg(target_os = "linux")]
    uniform1i: unsafe extern "C" fn(c_int, c_int),
    #[cfg(target_os = "linux")]
    uniform4f: unsafe extern "C" fn(c_int, c_float, c_float, c_float, c_float),
    gen_buffers: unsafe extern "C" fn(c_int, *mut c_uint),
    bind_buffer: unsafe extern "C" fn(c_uint, c_uint),
    buffer_data: unsafe extern "C" fn(c_uint, isize, *const c_void, c_uint),
    delete_buffers: unsafe extern "C" fn(c_int, *const c_uint),
    enable_vertex_attrib_array: unsafe extern "C" fn(c_uint),
    vertex_attrib_pointer: unsafe extern "C" fn(c_uint, c_int, c_uint, u8, c_int, *const c_void),
    draw_arrays: unsafe extern "C" fn(c_uint, c_int, c_int),
    #[cfg(target_os = "linux")]
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    #[cfg(target_os = "linux")]
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    #[cfg(target_os = "linux")]
    active_texture: unsafe extern "C" fn(c_uint),
    #[cfg(target_os = "linux")]
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
}

unsafe fn load_proc<T: Copy>(display: &GlDisplay, name: &str) -> Result<T, String> {
    let ptr = display.get_proc_address(name);
    if ptr.is_null() {
        return Err(format!("missing required GL symbol: {name}"));
    }
    Ok(std::mem::transmute_copy(&ptr))
}

unsafe fn load_proc_fallback<T: Copy>(
    display: &GlDisplay,
    primary: &str,
    fallback: &str,
) -> Result<T, String> {
    load_proc(display, primary).or_else(|_| load_proc(display, fallback))
}

impl GlProcs {
    fn load(display: &GlDisplay) -> Result<Self, String> {
        unsafe {
            Ok(Self {
                viewport: load_proc(display, "glViewport")?,
                bind_framebuffer: load_proc_fallback(
                    display,
                    "glBindFramebuffer",
                    "glBindFramebufferEXT",
                )?,
                clear_color: load_proc(display, "glClearColor")?,
                clear: load_proc(display, "glClear")?,
                create_shader: load_proc(display, "glCreateShader")?,
                shader_source: load_proc(display, "glShaderSource")?,
                compile_shader: load_proc(display, "glCompileShader")?,
                get_shaderiv: load_proc(display, "glGetShaderiv")?,
                get_shader_info_log: load_proc(display, "glGetShaderInfoLog")?,
                delete_shader: load_proc(display, "glDeleteShader")?,
                create_program: load_proc(display, "glCreateProgram")?,
                attach_shader: load_proc(display, "glAttachShader")?,
                bind_attrib_location: load_proc(display, "glBindAttribLocation")?,
                link_program: load_proc(display, "glLinkProgram")?,
                get_programiv: load_proc(display, "glGetProgramiv")?,
                get_program_info_log: load_proc(display, "glGetProgramInfoLog")?,
                delete_program: load_proc(display, "glDeleteProgram")?,
                use_program: load_proc(display, "glUseProgram")?,
                get_uniform_location: load_proc(display, "glGetUniformLocation")?,
                uniform1f: load_proc(display, "glUniform1f")?,
                #[cfg(target_os = "linux")]
                uniform1i: load_proc(display, "glUniform1i")?,
                #[cfg(target_os = "linux")]
                uniform4f: load_proc(display, "glUniform4f")?,
                gen_buffers: load_proc(display, "glGenBuffers")?,
                bind_buffer: load_proc(display, "glBindBuffer")?,
                buffer_data: load_proc(display, "glBufferData")?,
                delete_buffers: load_proc(display, "glDeleteBuffers")?,
                enable_vertex_attrib_array: load_proc(display, "glEnableVertexAttribArray")?,
                vertex_attrib_pointer: load_proc(display, "glVertexAttribPointer")?,
                draw_arrays: load_proc(display, "glDrawArrays")?,
                #[cfg(target_os = "linux")]
                gen_textures: load_proc(display, "glGenTextures")?,
                #[cfg(target_os = "linux")]
                delete_textures: load_proc(display, "glDeleteTextures")?,
                #[cfg(target_os = "linux")]
                active_texture: load_proc(display, "glActiveTexture")?,
                #[cfg(target_os = "linux")]
                bind_texture: load_proc(display, "glBindTexture")?,
            })
        }
    }

    fn compile_program(&self, vert_src: &str, frag_src: &str) -> Result<c_uint, String> {
        unsafe {
            let vs = self.compile_shader(GL_VERTEX_SHADER, vert_src)?;
            let fs = match self.compile_shader(GL_FRAGMENT_SHADER, frag_src) {
                Ok(s) => s,
                Err(e) => {
                    (self.delete_shader)(vs);
                    return Err(e);
                }
            };
            let prog = (self.create_program)();
            (self.attach_shader)(prog, vs);
            (self.attach_shader)(prog, fs);
            (self.bind_attrib_location)(prog, 0, b"aPos\0".as_ptr() as *const c_char);
            (self.bind_attrib_location)(prog, 1, b"aUv\0".as_ptr() as *const c_char);
            (self.link_program)(prog);
            (self.delete_shader)(vs);
            (self.delete_shader)(fs);

            let mut ok: c_int = 0;
            (self.get_programiv)(prog, GL_LINK_STATUS, &mut ok);
            if ok == 0 {
                let mut log = [0u8; 512];
                let mut len: c_int = 0;
                (self.get_program_info_log)(
                    prog,
                    log.len() as c_int,
                    &mut len,
                    log.as_mut_ptr() as *mut c_char,
                );
                (self.delete_program)(prog);
                let msg = String::from_utf8_lossy(&log[..len.max(0) as usize]).into_owned();
                return Err(format!("GL program link failed: {msg}"));
            }
            Ok(prog)
        }
    }

    unsafe fn compile_shader(&self, stage: c_uint, src: &str) -> Result<c_uint, String> {
        let shader = (self.create_shader)(stage);
        let ptr = src.as_ptr() as *const c_char;
        let len = src.len() as c_int;
        (self.shader_source)(shader, 1, &ptr, &len);
        (self.compile_shader)(shader);
        let mut ok: c_int = 0;
        (self.get_shaderiv)(shader, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut log = [0u8; 512];
            let mut log_len: c_int = 0;
            (self.get_shader_info_log)(
                shader,
                log.len() as c_int,
                &mut log_len,
                log.as_mut_ptr() as *mut c_char,
            );
            (self.delete_shader)(shader);
            let msg = String::from_utf8_lossy(&log[..log_len.max(0) as usize]).into_owned();
            return Err(format!(
                "GL shader compile failed (stage=0x{stage:x}): {msg}"
            ));
        }
        Ok(shader)
    }

    fn uniform_loc(&self, prog: c_uint, name: &str) -> c_int {
        let cname = CString::new(name).expect("uniform name without NUL");
        unsafe { (self.get_uniform_location)(prog, cname.as_ptr()) }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct VideoProgram {
    prog: c_uint,
    u_uv_crop: c_int,
    u_flip_y: c_int,
    u_alpha: c_int,
    u_tex: c_int,
}

#[cfg(target_os = "linux")]
impl VideoProgram {
    fn compile(procs: &GlProcs, vert_src: &str, frag_src: &str) -> Result<Self, String> {
        let prog = procs.compile_program(vert_src, frag_src)?;
        Ok(Self {
            prog,
            u_uv_crop: procs.uniform_loc(prog, "uUvCrop"),
            u_flip_y: procs.uniform_loc(prog, "uFlipY"),
            u_alpha: procs.uniform_loc(prog, "uAlpha"),
            u_tex: procs.uniform_loc(prog, "uTex"),
        })
    }
}

#[cfg(target_os = "linux")]
struct VideoOverlay {
    // Dropped first (field order) so `eglDestroyImageKHR` runs strictly before `glDeleteTextures`
    // and before `GlDisplay` tears down `EGLDisplay`.
    stream: mzd_dmabuf_egl::DmabufTextureStream,
    oes_prog: Option<VideoProgram>,
    tex2d_prog: VideoProgram,
    video_tex: c_uint,
    last_reconnect: Option<Instant>,
}

#[cfg(target_os = "linux")]
impl VideoOverlay {
    fn try_new(display: &GlDisplay, procs: &GlProcs) -> Option<Self> {
        if !display.is_gles() {
            return None;
        }
        let egl_dpy = display.egl_display()?;
        let importer = match unsafe { mzd_dmabuf_egl::EglDmabufImporter::for_display(egl_dpy) } {
            Ok(imp) => imp,
            Err(e) => {
                eprintln!("[hello-gles2] DMABUF video import disabled: {e}");
                return None;
            }
        };
        let mut video_tex: c_uint = 0;
        unsafe { (procs.gen_textures)(1, &mut video_tex) };
        let stream = match mzd_dmabuf_egl::DmabufTextureStream::new_disconnected(
            mzd_dmabuf_egl::resolve_video_sock_path(),
            importer,
            video_tex,
        ) {
            Ok(s) => s,
            Err(e) => {
                unsafe { (procs.delete_textures)(1, &video_tex) };
                eprintln!("[hello-gles2] DMABUF stream setup failed: {e}");
                return None;
            }
        };
        let tex2d_prog = match VideoProgram::compile(
            procs,
            mzd_dmabuf_egl::shaders::FULLSCREEN_QUAD_VERT,
            mzd_dmabuf_egl::shaders::TEXTURE_2D_FRAG,
        ) {
            Ok(p) => p,
            Err(e) => {
                drop(stream);
                unsafe { (procs.delete_textures)(1, &video_tex) };
                eprintln!("[hello-gles2] DMABUF 2D shader failed: {e}");
                return None;
            }
        };
        let oes_prog = VideoProgram::compile(
            procs,
            mzd_dmabuf_egl::shaders::FULLSCREEN_QUAD_VERT,
            mzd_dmabuf_egl::shaders::EXTERNAL_OES_FRAG,
        )
        .ok();
        Some(Self {
            stream,
            oes_prog,
            tex2d_prog,
            video_tex,
            last_reconnect: None,
        })
    }

    fn try_draw(&mut self, p: GlProcs) -> bool {
        let retry_due = match self.last_reconnect {
            None => true,
            Some(t) => t.elapsed() >= Duration::from_millis(500),
        };
        if !self.stream.is_connected() && retry_due {
            self.last_reconnect = Some(Instant::now());
            let _ = self.stream.reconnect();
        }
        let Ok(Some(frame)) = self.stream.poll_and_bind() else {
            return false;
        };
        let (prog, target) = match frame.texture_target {
            mzd_dmabuf_egl::TextureTarget::ExternalOes => {
                (self.oes_prog, mzd_dmabuf_egl::GL_TEXTURE_EXTERNAL_OES)
            }
            mzd_dmabuf_egl::TextureTarget::Texture2d => {
                (Some(self.tex2d_prog), mzd_dmabuf_egl::GL_TEXTURE_2D)
            }
        };
        let Some(vp) = prog else {
            return false;
        };
        // Top-down DMABUF -> bottom-up GL quad (crop-exact on macroblock-padded NV12).
        let uv = frame.uv_crop_bottom_up();
        unsafe {
            (p.use_program)(vp.prog);
            (p.uniform4f)(vp.u_uv_crop, uv[0], uv[1], uv[2], uv[3]);
            (p.uniform1f)(vp.u_flip_y, 0.0);
            (p.uniform1f)(vp.u_alpha, 1.0);
            (p.active_texture)(GL_TEXTURE0);
            (p.bind_texture)(target, frame.texture_id);
            (p.uniform1i)(vp.u_tex, 0);
            (p.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            (p.bind_texture)(target, 0);
        }
        true
    }
}

/// Owns all GL programs, VBOs, and optional Linux DMABUF stream.
///
/// **Drop contract:** ALWAYS drop `GlRenderer` strictly BEFORE dropping `GlDisplay`!
pub(crate) struct GlRenderer {
    #[cfg(target_os = "linux")]
    video: Option<VideoOverlay>,
    procs: GlProcs,
    dash_prog: c_uint,
    u_time: c_int,
    u_night: c_int,
    u_vol_frac: c_int,
    vbo: c_uint,
}

impl GlRenderer {
    pub(crate) fn new(display: &GlDisplay) -> Result<Self, String> {
        let procs = GlProcs::load(display)?;
        let dash_prog = procs.compile_program(QUAD_VERT, DASH_FRAG)?;
        let u_time = procs.uniform_loc(dash_prog, "uTime");
        let u_night = procs.uniform_loc(dash_prog, "uNight");
        let u_vol_frac = procs.uniform_loc(dash_prog, "uVolFrac");

        // Interleaved fullscreen triangle-strip quad: [pos_x, pos_y, uv_u, uv_v].
        let quad: [c_float; 16] = [
            -1.0, -1.0, 0.0, 0.0, //
            1.0, -1.0, 1.0, 0.0, //
            -1.0, 1.0, 0.0, 1.0, //
            1.0, 1.0, 1.0, 1.0,
        ];
        let mut vbo: c_uint = 0;
        unsafe {
            (procs.gen_buffers)(1, &mut vbo);
            (procs.bind_buffer)(GL_ARRAY_BUFFER, vbo);
            (procs.buffer_data)(
                GL_ARRAY_BUFFER,
                std::mem::size_of_val(&quad) as isize,
                quad.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
        }

        #[cfg(target_os = "linux")]
        let video = VideoOverlay::try_new(display, &procs);

        Ok(Self {
            #[cfg(target_os = "linux")]
            video,
            procs,
            dash_prog,
            u_time,
            u_night,
            u_vol_frac,
            vbo,
        })
    }

    pub(crate) fn draw_frame(
        &mut self,
        display: &mut GlDisplay,
        snap: &MzdStateShm,
        elapsed_s: f32,
    ) {
        let p = self.procs;
        let stride = (4 * std::mem::size_of::<c_float>()) as c_int;
        let uv_off = (2 * std::mem::size_of::<c_float>()) as *const c_void;
        unsafe {
            (p.bind_framebuffer)(GL_FRAMEBUFFER, display.default_framebuffer());
            (p.viewport)(0, 0, display.width() as c_int, display.height() as c_int);
            (p.clear_color)(0.02, 0.03, 0.05, 1.0);
            (p.clear)(GL_COLOR_BUFFER_BIT);
            (p.bind_buffer)(GL_ARRAY_BUFFER, self.vbo);
            (p.enable_vertex_attrib_array)(0);
            (p.vertex_attrib_pointer)(0, 2, GL_FLOAT, 0, stride, ptr::null());
            (p.enable_vertex_attrib_array)(1);
            (p.vertex_attrib_pointer)(1, 2, GL_FLOAT, 0, stride, uv_off);
        }

        #[cfg(target_os = "linux")]
        let draw_dash = !self.video.as_mut().is_some_and(|v| v.try_draw(p));
        #[cfg(not(target_os = "linux"))]
        let draw_dash = true;

        if draw_dash {
            let night = if snap.is_night_mode() { 1.0 } else { 0.0 };
            let vol_frac = f32::from(snap.volume) / f32::from(snap.max_volume.max(1));
            unsafe {
                (p.use_program)(self.dash_prog);
                (p.uniform1f)(self.u_time, elapsed_s);
                (p.uniform1f)(self.u_night, night);
                (p.uniform1f)(self.u_vol_frac, vol_frac.clamp(0.0, 1.0));
                (p.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            }
        }

        if let Err(e) = display.swap_buffers() {
            eprintln!("[hello-gles2] warn: swap_buffers failed: {e}");
        }

        #[cfg(target_os = "linux")]
        if let Some(video) = self.video.as_mut() {
            video.stream.on_post_vsync_swap();
        }
    }
}

impl Drop for GlRenderer {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(video) = self.video.take() {
            // Destroy EGLImageKHR handles BEFORE deleting GL textures or programs!
            let VideoOverlay {
                stream,
                oes_prog,
                tex2d_prog,
                video_tex,
                ..
            } = video;
            drop(stream);
            unsafe {
                (self.procs.delete_textures)(1, &video_tex);
                if let Some(vp) = oes_prog {
                    (self.procs.delete_program)(vp.prog);
                }
                (self.procs.delete_program)(tex2d_prog.prog);
            }
        }
        unsafe {
            (self.procs.delete_program)(self.dash_prog);
            (self.procs.delete_buffers)(1, &self.vbo);
        }
    }
}

/// Holds an active `GlRenderer` + `GlDisplay` with enforced teardown order:
/// `GlRenderer` (DMABUF `EGLImageKHR`s + GL textures/programs/VBO) ALWAYS drops before `GlDisplay`.
pub(crate) struct ActiveGl {
    renderer: Option<GlRenderer>,
    display: Option<GlDisplay>,
}

impl ActiveGl {
    pub(crate) fn new(display: GlDisplay) -> Result<Self, String> {
        let renderer = match GlRenderer::new(&display) {
            Ok(r) => r,
            Err(e) => {
                drop(display);
                return Err(e);
            }
        };
        Ok(Self {
            renderer: Some(renderer),
            display: Some(display),
        })
    }

    fn display(&self) -> &GlDisplay {
        self.display.as_ref().expect("ActiveGl display alive")
    }

    fn display_mut(&mut self) -> &mut GlDisplay {
        self.display.as_mut().expect("ActiveGl display alive")
    }

    pub(crate) fn draw_frame(&mut self, snap: &MzdStateShm, elapsed_s: f32) {
        if let (Some(renderer), Some(display)) = (self.renderer.as_mut(), self.display.as_mut()) {
            renderer.draw_frame(display, snap, elapsed_s);
        }
    }
}

impl Drop for ActiveGl {
    fn drop(&mut self) {
        // Strict drop order: destroy DMABUF EGLImages + GL programs/VBO BEFORE tearing down GlDisplay.
        drop(self.renderer.take());
        drop(self.display.take());
    }
}

impl DrmMasterControl for ActiveGl {
    fn is_master(&self) -> bool {
        self.display().is_master()
    }

    fn drop_master(&mut self) -> Result<(), DisplayError> {
        self.display_mut().drop_master()
    }

    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        self.display_mut().reclaim_master()
    }
}
