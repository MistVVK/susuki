//! VAAPI で復号したフレームから、輝度の面だけを直接読み出す。
//!
//! `av_hwframe_transfer_data` は vaGetImage で全部の面を画像へ複製してから、その画像を
//! memcpy で読み出す。読み出し元は CPU のキャッシュが効かない書き込み結合 (USWC) の
//! メモリで、通常の読み込みは遅く、CPU 時間の 6 割を占めた。面を直接参照し (vaDeriveImage)、
//! 輝度の面だけをストリーミング読み込み (SSE4.1 movntdqa) でキャッシュの効くメモリへ移す。

use std::ffi::c_void;

use crate::luma::{self, Luma};
use crate::sys;

type VaStatus = i32;
const VA_STATUS_SUCCESS: VaStatus = 0;

/// va.h の VAImageFormat。
#[repr(C)]
#[derive(Default)]
struct VaImageFormat {
    fourcc: u32,
    byte_order: u32,
    bits_per_pixel: u32,
    depth: u32,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
    alpha_mask: u32,
    va_reserved: [u32; 4],
}

/// va.h の VAImage。
#[repr(C)]
#[derive(Default)]
struct VaImage {
    image_id: u32,
    format: VaImageFormat,
    buf: u32,
    width: u16,
    height: u16,
    data_size: u32,
    num_planes: u32,
    pitches: [u32; 3],
    offsets: [u32; 3],
    num_palette_entries: i32,
    entry_bytes: i32,
    component_order: [i8; 4],
    va_reserved: [u32; 4],
}

/// 使う libva の関数 (FFmpeg が読み込んだ libva.so.2 と同じものを読み込む)。
struct Api {
    _lib: libloading::Library,
    sync_surface: unsafe extern "C" fn(*mut c_void, u32) -> VaStatus,
    derive_image: unsafe extern "C" fn(*mut c_void, u32, *mut VaImage) -> VaStatus,
    map_buffer: unsafe extern "C" fn(*mut c_void, u32, *mut *mut c_void) -> VaStatus,
    unmap_buffer: unsafe extern "C" fn(*mut c_void, u32) -> VaStatus,
    destroy_image: unsafe extern "C" fn(*mut c_void, u32) -> VaStatus,
}

/// 輝度の面の読み出し先 (キャッシュの効くメモリ) を保持する。
pub struct VaapiLumaDownload {
    /// libva の関数。`new()` で読み込み、解放まで使う。
    api: Api,
    /// 輝度の面を移すバッファ (`download()` で大きさを合わせて使い回す)。
    plane: Vec<u8>,
    /// vaDeriveImage が使えない (失敗した) ことが分かったら true。以後は FFmpeg の読み出しを使う。
    derive_failed: bool,
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

impl VaapiLumaDownload {
    /// libva を読み込む。読み込めなければ None (呼び出し側は FFmpeg の読み出しを使う)。
    pub fn new() -> Option<Self> {
        // SAFETY: libva.so.2 の関数の型は va.h の宣言どおり。
        unsafe {
            let lib = libloading::Library::new("libva.so.2").ok()?;
            let api = Api {
                sync_surface: *lib.get(b"vaSyncSurface\0").ok()?,
                derive_image: *lib.get(b"vaDeriveImage\0").ok()?,
                map_buffer: *lib.get(b"vaMapBuffer\0").ok()?,
                unmap_buffer: *lib.get(b"vaUnmapBuffer\0").ok()?,
                destroy_image: *lib.get(b"vaDestroyImage\0").ok()?,
                _lib: lib,
            };
            Some(Self {
                api,
                plane: Vec::new(),
                derive_failed: false,
            })
        }
    }

    /// VAAPI のフレームの輝度の面を読み出し、8 bit の輝度画像を作る。
    ///
    /// Returns:
    ///     Ok(Some): 読み出せた。Ok(None): 面を直接参照できない、または対応していない画素形式
    ///     (FFmpeg の読み出しを使う)。Err: libva の呼び出しに失敗した。
    ///
    /// # Safety
    /// `frame` は VAAPI の HW フレーム (hw_frames_ctx を持つ) であること。
    pub unsafe fn download(&mut self, frame: &sys::AVFrame) -> Result<Option<Luma>, String> {
        if self.derive_failed {
            return Ok(None);
        }
        let frames = (*frame.hw_frames_ctx).data as *const sys::AVHWFramesContext;
        let sw_format = (*frames).sw_format;
        // 面の並びが分かっている形式だけを扱う (輝度が先頭の面)
        let (expected, bytes) = match sw_format {
            sys::AVPixelFormat_AV_PIX_FMT_NV12 => (fourcc(b"NV12"), 1),
            sys::AVPixelFormat_AV_PIX_FMT_P010LE => (fourcc(b"P010"), 2),
            _ => return Ok(None),
        };
        let (w, h) = (frame.width as usize, frame.height as usize);
        if w == 0 || h == 0 {
            return Ok(None);
        }
        // AVVAAPIDeviceContext の先頭は VADisplay、フレームの data[3] は VASurfaceID
        let display = *((*(*frames).device_ctx).hwctx as *const *mut c_void);
        let surface = frame.data[3] as usize as u32;

        let rc = (self.api.sync_surface)(display, surface);
        if rc != VA_STATUS_SUCCESS {
            return Err(format!("vaSyncSurface failed rc={rc}"));
        }
        let mut image = VaImage::default();
        if (self.api.derive_image)(display, surface, &mut image) != VA_STATUS_SUCCESS {
            // ドライバや面の形式によっては直接参照できない。以後は FFmpeg の読み出しを使う
            self.derive_failed = true;
            return Ok(None);
        }
        let pitch = image.pitches[0] as usize;
        let result = if image.format.fourcc != expected
            || (image.width as usize) < w
            || (image.height as usize) < h
            || pitch < w * bytes
        {
            Ok(None)
        } else {
            let mut mapped: *mut c_void = std::ptr::null_mut();
            let rc = (self.api.map_buffer)(display, image.buf, &mut mapped);
            if rc != VA_STATUS_SUCCESS {
                Err(format!("vaMapBuffer failed rc={rc}"))
            } else {
                // 輝度の各行をキャッシュ の効くバッファへ移してから 8 bit にする
                let row_bytes = w * bytes;
                self.plane.resize(row_bytes * h, 0);
                let base = (mapped as *const u8).add(image.offsets[0] as usize);
                for y in 0..h {
                    copy_uncached(
                        base.add(y * pitch),
                        self.plane.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
                let rc = (self.api.unmap_buffer)(display, image.buf);
                if rc != VA_STATUS_SUCCESS {
                    Err(format!("vaUnmapBuffer failed rc={rc}"))
                } else {
                    Ok(Some(luma::luma_from_plane(
                        self.plane.as_ptr(),
                        row_bytes,
                        w,
                        h,
                        sw_format,
                        luma::frame_is_full_range(frame),
                    )))
                }
            }
        };
        let rc = (self.api.destroy_image)(display, image.image_id);
        if rc != VA_STATUS_SUCCESS && result.is_ok() {
            return Err(format!("vaDestroyImage failed rc={rc}"));
        }
        result
    }
}

/// 書き込み結合のメモリから読み出す。SSE4.1 があれば、16 バイト境界から先を
/// ストリーミング読み込み (movntdqa) で読む。結果は通常の複製と同じ。
///
/// # Safety
/// `src` から `len` バイトを読め、`dst` へ `len` バイトを書けること。
unsafe fn copy_uncached(src: *const u8, dst: *mut u8, len: usize) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("sse4.1") {
        copy_stream_sse41(src, dst, len);
        return;
    }
    std::ptr::copy_nonoverlapping(src, dst, len);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn copy_stream_sse41(src: *const u8, dst: *mut u8, len: usize) {
    use std::arch::x86_64::*;
    // movntdqa は 16 バイト境界の読み込みだけなので、先頭の端数は通常の複製にする
    let head = (src.align_offset(16)).min(len);
    std::ptr::copy_nonoverlapping(src, dst, head);
    let mut i = head;
    while i + 64 <= len {
        let a = _mm_stream_load_si128(src.add(i) as *const __m128i);
        let b = _mm_stream_load_si128(src.add(i + 16) as *const __m128i);
        let c = _mm_stream_load_si128(src.add(i + 32) as *const __m128i);
        let d = _mm_stream_load_si128(src.add(i + 48) as *const __m128i);
        _mm_storeu_si128(dst.add(i).cast(), a);
        _mm_storeu_si128(dst.add(i + 16).cast(), b);
        _mm_storeu_si128(dst.add(i + 32).cast(), c);
        _mm_storeu_si128(dst.add(i + 48).cast(), d);
        i += 64;
    }
    std::ptr::copy_nonoverlapping(src.add(i), dst.add(i), len - i);
}
