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
//!   `NV12`/`YU12`; `GL_TEXTURE_2D` + `DRM_FORMAT_MOD_LINEAR` with fallback retry for `RG16`)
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
    use super::tests::{
        mk_present, mock_procs, recv_release, reset_mock_egl, send_pod_with_fds, MockL1Server,
        MOCK_EGL, MOCK_EGL_LOCK,
    };
    use super::*;
    use mzd_protocol::dmabuf::{
        DMABUF_CMD_PRESENT, DMABUF_CMD_REGISTER_V1, DMABUF_CMD_REGISTER_V2, DMABUF_CMD_STOP,
    };
    use mzd_protocol::{CameraSignalState, DmabufPresent, DmabufRegV1, DmabufRegV2, DmabufStop};
    use std::fs::File;
    use std::os::fd::AsRawFd;

    #[test]
    fn e2e_stream_connects_registers_presents_releases_and_restarts_cleanly() {
        let _guard = MOCK_EGL_LOCK.lock().unwrap();
        reset_mock_egl(false);

        let srv = MockL1Server::bind("e2e");
        let fake_display = 0x5678usize as EglDisplay;
        let imp = unsafe { EglDmabufImporter::from_procs(fake_display, mock_procs()) }.unwrap();
        let mut stream = DmabufTextureStream::connect(&srv.path, imp, 99).unwrap();
        let peer = srv.accept();

        // 1. Producer sends REGISTER_BUFFERS_V2 (RG16 camera, count=2, plus 1 excess fd closed cleanly!)
        let f0 = File::open("/dev/null").unwrap();
        let f1 = File::open("/dev/null").unwrap();
        let f_extra = File::open("/dev/null").unwrap();
        let reg_v2 = DmabufRegV2 {
            cmd: DMABUF_CMD_REGISTER_V2,
            count: 2,
            width: 720,
            height: 480,
            y_stride: 1440,
            u_offset: 0,
            v_offset: 0,
            uv_stride: 0,
            buf_size: 720 * 480 * 2,
            fourcc: DRM_FORMAT_RGB565,
        };
        send_pod_with_fds(
            peer.as_raw_fd(),
            &reg_v2,
            &[f0.as_raw_fd(), f1.as_raw_fd(), f_extra.as_raw_fd()],
        );

        // Send PRESENT slot 0 (camera signal LOCKED)
        let p0 = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 0,
            seq: 10,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_camera_signal(CameraSignalState::Locked),
        };
        send_pod_with_fds(peer.as_raw_fd(), &p0, &[]);

        let bound = stream.poll_and_bind().unwrap().expect("bound RG16 frame");
        assert_eq!(bound.texture_id, 99);
        assert_eq!(bound.texture_target, TextureTarget::Texture2d);
        assert_eq!(bound.width, 720);
        assert_eq!(bound.height, 480);
        assert_eq!(bound.crop, CropRect::full(720, 480));
        assert_eq!(bound.generation, 1);
        assert_eq!(bound.slot_index, 0);
        assert_eq!(bound.camera_signal_state, Some(CameraSignalState::Locked));

        // Send PRESENT slot 1 -> binds slot 1, retires slot 0 on on_post_vsync_swap()!
        let p1 = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 1,
            seq: 11,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_camera_signal(CameraSignalState::Locked),
        };
        send_pod_with_fds(peer.as_raw_fd(), &p1, &[]);
        let bound1 = stream.poll_and_bind().unwrap().expect("bound slot 1");
        assert_eq!(bound1.slot_index, 1);
        assert_eq!(stream.on_post_vsync_swap(), 1);
        assert_eq!(recv_release(peer.as_raw_fd()).buf_idx, 0);

        // 2. STOP keeps persistent connection alive, releases slot 1, and destroys EGLImages!
        let stop = DmabufStop {
            cmd: DMABUF_CMD_STOP,
        };
        send_pod_with_fds(peer.as_raw_fd(), &stop, &[]);
        assert_eq!(stream.poll_and_bind().unwrap(), None);
        assert!(
            stream.is_connected(),
            "CMD_STOP must keep Fork A socket connected"
        );
        assert_eq!(recv_release(peer.as_raw_fd()).buf_idx, 1);
        assert!(MOCK_EGL.lock().unwrap().live_images.is_empty());

        // 3. Re-register with v1 NV12 -> generation bumps to 2, binds GL_TEXTURE_EXTERNAL_OES!
        let reg_v1 = DmabufRegV1 {
            cmd: DMABUF_CMD_REGISTER_V1,
            count: 1,
            width: 800,
            height: 480,
            y_stride: 800,
            u_offset: 384_000,
            v_offset: 0,
            uv_stride: 800,
            buf_size: 576_000,
        };
        send_pod_with_fds(peer.as_raw_fd(), &reg_v1, &[f0.as_raw_fd()]);
        send_pod_with_fds(peer.as_raw_fd(), &mk_present(0, 1, 128), &[]);
        let bound2 = stream.poll_and_bind().unwrap().expect("bound NV12 frame");
        assert_eq!(bound2.generation, 2);
        assert_eq!(bound2.texture_target, TextureTarget::ExternalOes);
        assert_eq!(bound2.right_edge_luma, Some(128));

        // 4. Drop sends final RELEASE(0) and destroys remaining EGLImages cleanly!
        drop(stream);
        assert_eq!(recv_release(peer.as_raw_fd()).buf_idx, 0);
        assert!(MOCK_EGL.lock().unwrap().live_images.is_empty());
    }
}
