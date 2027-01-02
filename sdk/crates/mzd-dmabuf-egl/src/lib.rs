// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-dmabuf-egl` — Zero-opinion, zero-copy Vivante GC2000 DMABUF `EGLImageKHR` importer and
//! Fork A `SOCK_SEQPACKET` client for `mzd-kit` (`/run/mzd/video.sock` & `/run/mzd/camera.sock`).
//!
//! No windowing, no chrome, no layout, and zero build-time EGL/GLES library linkage — just clean
//! Rust plumbing connecting any Layer-2 Guest compositor to `mzd-vpu` (CODA960 `NV12`/`YU12`) and
//! `mzd-cam` (IPU2 IC `RG16`) with:
//! - Non-blocking Fork A `connect()` to L1-bound `/run/mzd/video.sock` and `/run/mzd/camera.sock`
//! - Generation-tracked, `OwnedFd`-backed, VSYNC-paced [`DmabufSlotRing`]
//! - Vivante GC2000-verified [`EglDmabufImporter`] (`GL_TEXTURE_EXTERNAL_OES` + BT.709 hints for
//!   `NV12`/`YU12`; `GL_TEXTURE_2D` + `DRM_FORMAT_MOD_LINEAR` for `RG16`)
//! - Strict teardown ordering (`eglDestroyImageKHR` before closing DMABUF FDs) and clean `RELEASE`
//! - Documented GLSL ES 1.00-compliant shaders ([`shaders`]) obeying Vivante GC2000 constraints.

pub mod attribs;
pub mod egl;
pub mod ipc;
pub mod ring;
pub mod shaders;
pub mod stream;

pub use attribs::{
    build_dmabuf_egl_attribs, build_dmabuf_egl_attribs_with_modifier, AttribError, CropRect,
    DmabufFrameDesc, DmabufGeometry, TextureTarget, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_NV12,
    DRM_FORMAT_RGB565, DRM_FORMAT_YUV420, EGL_LINUX_DMA_BUF_EXT, EGL_NONE, GL_TEXTURE_2D,
    GL_TEXTURE_EXTERNAL_OES, MAX_DMABUF_EGL_ATTRIBS,
};
pub use egl::{
    EglClientBuffer, EglContext, EglDisplay, EglDmabufImporter, EglGlesProcs, EglImageKhr,
    EglImportError, EGL_NO_CONTEXT, EGL_NO_DISPLAY, EGL_NO_IMAGE_KHR,
};
pub use ipc::{
    resolve_camera_sock_path, resolve_video_sock_path, DmabufIpcClient, DmabufIpcEvent,
    ENV_CAM_SOCK, ENV_VPU_VIDEO_SOCK,
};
pub use ring::{
    DmabufSlotRing, PendingSlot, PresentMeta, RingTransition, MAX_PENDING_DMABUFS,
    MAX_RETIRING_DMABUFS,
};
pub use stream::{BoundTextureFrame, DmabufTextureStream, StreamError};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod e2e_tests {
    // Anchored by `mzd-protocol::catalog` (`VideoCoda960Decode` evidence symbol).
    #[test]
    fn e2e_stream_connects_registers_presents_releases_and_restarts_cleanly() {
        super::tests::run_e2e_stream_test();
    }
}
