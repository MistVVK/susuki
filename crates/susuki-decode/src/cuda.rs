//! NVDEC で復号したフレームから、輝度の面だけをページ固定のメモリへ直接読み出す。
//!
//! `av_hwframe_transfer_data` は色差を含む全部の面を、ページ固定でないメモリへ読み出す。
//! この場合 CUDA のドライバは CPU で中継の複製をするため、読み出しが CPU 時間の 3 割を占めた。
//! 輝度の面だけを、ページ固定のメモリへ DMA で読み出してから 8 bit の輝度画像を作る。

use std::ffi::c_void;

use crate::luma::{self, Luma};
use crate::sys;

type CuResult = i32;
const CUDA_SUCCESS: CuResult = 0;
const CU_MEMORYTYPE_HOST: u32 = 1;
const CU_MEMORYTYPE_DEVICE: u32 = 2;

/// cuda.h の CUDA_MEMCPY2D (v2)。
#[repr(C)]
struct Memcpy2d {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    src_host: *const c_void,
    src_device: u64,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    dst_host: *mut c_void,
    dst_device: u64,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

/// libavutil/hwcontext_cuda.h の AVCUDADeviceContext の先頭 (CUDA の文脈とストリーム)。
#[repr(C)]
struct CudaDeviceContext {
    cuda_ctx: *mut c_void,
    stream: *mut c_void,
}

/// 使う CUDA ドライバ API (libcuda.so.1 から読み込む)。
struct Api {
    _lib: libloading::Library,
    ctx_push: unsafe extern "C" fn(*mut c_void) -> CuResult,
    ctx_pop: unsafe extern "C" fn(*mut *mut c_void) -> CuResult,
    memcpy_2d_async: unsafe extern "C" fn(*const Memcpy2d, *mut c_void) -> CuResult,
    stream_sync: unsafe extern "C" fn(*mut c_void) -> CuResult,
    mem_alloc_host: unsafe extern "C" fn(*mut *mut c_void, usize) -> CuResult,
    mem_free_host: unsafe extern "C" fn(*mut c_void) -> CuResult,
}

/// 読み出し先のページ固定のメモリと、それを確保した CUDA の文脈を保持する。
pub struct CudaLumaDownload {
    /// libcuda の関数。`new()` で読み込み、解放まで使う。
    api: Api,
    /// ページ固定のメモリ (`download()` で必要な大きさに確保し直す。未確保なら null)。
    host: *mut u8,
    /// host の大きさ (バイト)。
    capacity: usize,
    /// host を確保した CUDA の文脈。解放のときに同じ文脈で解放する。
    host_ctx: *mut c_void,
}

impl CudaLumaDownload {
    /// libcuda を読み込む。読み込めなければ None (呼び出し側は FFmpeg の読み出しを使う)。
    pub fn new() -> Option<Self> {
        // SAFETY: libcuda.so.1 の関数の型は CUDA ドライバ API の宣言どおり。
        unsafe {
            let lib = libloading::Library::new("libcuda.so.1").ok()?;
            let api = Api {
                ctx_push: *lib.get(b"cuCtxPushCurrent_v2\0").ok()?,
                ctx_pop: *lib.get(b"cuCtxPopCurrent_v2\0").ok()?,
                memcpy_2d_async: *lib.get(b"cuMemcpy2DAsync_v2\0").ok()?,
                stream_sync: *lib.get(b"cuStreamSynchronize\0").ok()?,
                mem_alloc_host: *lib.get(b"cuMemAllocHost_v2\0").ok()?,
                mem_free_host: *lib.get(b"cuMemFreeHost\0").ok()?,
                _lib: lib,
            };
            Some(Self {
                api,
                host: std::ptr::null_mut(),
                capacity: 0,
                host_ctx: std::ptr::null_mut(),
            })
        }
    }

    /// CUDA のフレームの輝度の面を読み出し、8 bit の輝度画像を作る。
    ///
    /// Returns:
    ///     Ok(Some): 読み出せた。Ok(None): 対応していない画素形式 (FFmpeg の読み出しを使う)。
    ///     Err: CUDA の呼び出しに失敗した。
    ///
    /// # Safety
    /// `frame` は CUDA の HW フレーム (hw_frames_ctx を持つ) であること。
    pub unsafe fn download(&mut self, frame: &sys::AVFrame) -> Result<Option<Luma>, String> {
        let frames = (*frame.hw_frames_ctx).data as *const sys::AVHWFramesContext;
        let sw_format = (*frames).sw_format;
        let desc = sys::av_pix_fmt_desc_get(sw_format);
        // 輝度が先頭の面にあり、1 画素 1 か 2 バイトで並ぶ形式だけを扱う (NV12 / P010 / P016 など)
        if desc.is_null() {
            return Ok(None);
        }
        let comp = (*desc).comp[0];
        let bytes = comp.step as usize;
        if comp.plane != 0 || comp.offset != 0 || !(bytes == 1 || bytes == 2) {
            return Ok(None);
        }
        let (w, h) = (frame.width as usize, frame.height as usize);
        if w == 0 || h == 0 || frame.data[0].is_null() {
            return Ok(None);
        }
        let device = (*(*frames).device_ctx).hwctx as *const CudaDeviceContext;
        let (ctx, stream) = ((*device).cuda_ctx, (*device).stream);
        let pitch = w * bytes;
        let size = pitch * h;

        let check = |rc: CuResult, what: &str| {
            if rc == CUDA_SUCCESS {
                Ok(())
            } else {
                Err(format!("{what} failed rc={rc}"))
            }
        };
        check((self.api.ctx_push)(ctx), "cuCtxPushCurrent")?;
        let result = (|| {
            // 足りなければ、ページ固定のメモリを確保し直す
            if self.capacity < size || self.host_ctx != ctx {
                self.release_current();
                let mut p: *mut c_void = std::ptr::null_mut();
                check((self.api.mem_alloc_host)(&mut p, size), "cuMemAllocHost")?;
                self.host = p as *mut u8;
                self.capacity = size;
                self.host_ctx = ctx;
            }
            let copy = Memcpy2d {
                src_x_in_bytes: 0,
                src_y: 0,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_host: std::ptr::null(),
                src_device: frame.data[0] as u64,
                src_array: std::ptr::null_mut(),
                src_pitch: frame.linesize[0] as usize,
                dst_x_in_bytes: 0,
                dst_y: 0,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: self.host as *mut c_void,
                dst_device: 0,
                dst_array: std::ptr::null_mut(),
                dst_pitch: pitch,
                width_in_bytes: pitch,
                height: h,
            };
            // FFmpeg の読み出しと同じく、復号に使ったストリームで複製して待つ
            check((self.api.memcpy_2d_async)(&copy, stream), "cuMemcpy2DAsync")?;
            check((self.api.stream_sync)(stream), "cuStreamSynchronize")
        })();
        let mut popped: *mut c_void = std::ptr::null_mut();
        let pop = check((self.api.ctx_pop)(&mut popped), "cuCtxPopCurrent");
        result?;
        pop?;
        Ok(Some(luma::luma_from_plane(
            self.host,
            pitch,
            w,
            h,
            sw_format,
            luma::frame_is_full_range(frame),
        )))
    }

    /// ページ固定のメモリを解放する (確保した文脈が現在の文脈であること)。
    unsafe fn release_current(&mut self) {
        if !self.host.is_null() {
            // 解放の失敗は、文脈の破棄と一緒に解放されるため無視してよい
            let _ = (self.api.mem_free_host)(self.host as *mut c_void);
            self.host = std::ptr::null_mut();
            self.capacity = 0;
        }
    }
}

impl Drop for CudaLumaDownload {
    fn drop(&mut self) {
        // 確保した文脈を現在の文脈にしてから解放する。復号器 (と CUDA の文脈) より先に呼ぶこと。
        // SAFETY: host_ctx は host を確保した文脈で、復号器が保持している間は有効。
        unsafe {
            if self.host.is_null() || (self.api.ctx_push)(self.host_ctx) != CUDA_SUCCESS {
                return;
            }
            self.release_current();
            let mut popped: *mut c_void = std::ptr::null_mut();
            let _ = (self.api.ctx_pop)(&mut popped);
        }
    }
}
