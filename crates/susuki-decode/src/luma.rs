//! Design 6.0: canonical 8-bit luma generation from decoded frames.
//! Bit-depth reduction matches Kikyo logoframe-native-luma.patch
//! (`build_luma_to_8bit`), the design's compatibility anchor.

use crate::sys;

#[derive(Debug, Clone)]
pub struct Luma {
    pub width: usize,
    pub height: usize,
    /// one byte per pixel, row stride = width (data is copied out of the frame)
    pub data: Vec<u8>,
}

/// bit depth of the luma component of an AVFrame's pixel format.
pub fn frame_bit_depth(frame: &sys::AVFrame) -> u32 {
    format_bit_depth(frame.format)
}

/// bit depth of the luma component of a pixel format.
pub fn format_bit_depth(format: sys::AVPixelFormat) -> u32 {
    unsafe {
        let desc = sys::av_pix_fmt_desc_get(format);
        if desc.is_null() {
            return 8;
        }
        (*desc).comp[0].depth.max(8) as u32
    }
}

/// §6.0 rule 2-3: limited/full range from frame->color_range; no range expansion
/// for 8-bit limited (design: analyze the same raw luma values the reference got).
pub fn frame_is_full_range(frame: &sys::AVFrame) -> bool {
    frame.color_range == sys::AVColorRange_AVCOL_RANGE_JPEG
}

/// Extract 8-bit Y plane from a system-memory frame (after hw transfer).
/// Interlaced field selection (§6.0 rule 4) is applied by analyzers via
/// line stride; the plane itself is delivered whole.
///
/// # Safety
/// `frame` must be a valid, complete decoded AVFrame in software pixel formats.
pub unsafe fn extract_luma(frame: &sys::AVFrame) -> Option<Luma> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    if w == 0 || h == 0 || frame.data[0].is_null() {
        return None;
    }
    Some(luma_from_plane(
        frame.data[0],
        frame.linesize[0] as usize,
        w,
        h,
        frame.format,
        frame_is_full_range(frame),
    ))
}

/// 輝度の面 (system memory) から 8 bit の輝度画像を作る。
///
/// # Safety
/// `plane` は `format` の輝度の面で、`stride` 間隔の `h` 行・各行 `w` 画素を読めること。
pub unsafe fn luma_from_plane(
    plane: *const u8,
    stride: usize,
    w: usize,
    h: usize,
    format: sys::AVPixelFormat,
    full: bool,
) -> Luma {
    let depth = format_bit_depth(format);
    let mut out = vec![0u8; w * h];
    if depth <= 8 {
        for y in 0..h {
            let src = std::slice::from_raw_parts(plane.add(y * stride), w);
            out[y * w..y * w + w].copy_from_slice(src);
        }
    } else {
        // >8bit: samples are little-endian 16-bit units
        let max: i64 = (1i64 << depth) - 1;
        let shift = depth - 8;
        // P010 stores its 10-bit component in the high bits of each u16;
        // planar 10-bit formats store it in the low bits.
        let component_shift = (*sys::av_pix_fmt_desc_get(format)).comp[0].shift as u32;
        for y in 0..h {
            let row = std::slice::from_raw_parts((plane.add(y * stride)) as *const u16, w);
            let dst = &mut out[y * w..y * w + w];
            if full {
                for (d, &v) in dst.iter_mut().zip(row) {
                    let v = (v >> component_shift) as i64;
                    *d = ((v * 255 + max / 2) / max).min(255) as u8;
                }
            } else {
                narrow_limited(row, dst, component_shift, shift);
            }
        }
    }
    Luma {
        width: w,
        height: h,
        data: out,
    }
}

/// 限定範囲の 9〜16 bit の輝度を 8 bit に丸める: min((v >> cshift + 2^(shift-1)) >> shift, 255)。
/// SIMD 版は加算を飽和させるが、飽和する値はどれも 255 になるため結果はスカラー版と同じ。
/// 命令セットの選び方 (llvm-mca の見積もりと Zen 2 での実測による): 32 画素あたり、
/// AVX2 は SSE2 より Zen 2 で約 3 割速く、AVX-512BW は Sapphire Rapids / Zen 4 で AVX2 より速い。
///
/// Args:
///     src / dst: 1 行分の入力 (16 bit) と出力 (8 bit)。長さは同じ。
///     cshift: 成分の格納位置 (P010 などは上位 bit に入る)。
///     shift: bit 深度 - 8 (1〜8)。
fn narrow_limited(src: &[u16], dst: &mut [u8], cshift: u32, shift: u32) {
    debug_assert!(src.len() == dst.len() && (1..=8).contains(&shift));
    // SAFETY: 長さの揃った範囲だけを読み書きする。命令セットは simd_level() で確かめた。
    #[cfg(target_arch = "x86_64")]
    let done = unsafe {
        match simd_level() {
            SimdLevel::Avx512 => narrow_avx512(src, dst, cshift, shift),
            SimdLevel::Avx2 => narrow_avx2(src, dst, cshift, shift),
            SimdLevel::Base => narrow_sse2(src, dst, cshift, shift),
        }
    };
    #[cfg(not(target_arch = "x86_64"))]
    let done = 0;
    // 端数 (と x86_64 以外) はスカラーで計算する
    for (d, &v) in dst[done..].iter_mut().zip(&src[done..]) {
        let v = (v >> cshift) as u32;
        *d = ((v + (1 << (shift - 1))) >> shift).min(255) as u8;
    }
}

#[derive(Debug, Clone, Copy)]
enum SimdLevel {
    Base,
    Avx2,
    Avx512,
}

/// この CPU で使える一番広い命令セット (最初の呼び出しで調べて覚える)。
fn simd_level() -> SimdLevel {
    static LEVEL: std::sync::OnceLock<SimdLevel> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx512bw") {
                return SimdLevel::Avx512;
            }
            if is_x86_feature_detected!("avx2") {
                return SimdLevel::Avx2;
            }
        }
        SimdLevel::Base
    })
}

/// 8 画素ずつ: 右シフト、飽和加算で丸め、右シフト、符号付き飽和で 8 bit へ詰める
/// (シフト後の値は 32767 以下なので符号付き飽和でも 255 で止まる)。処理した画素数を返す。
#[cfg(target_arch = "x86_64")]
unsafe fn narrow_sse2(src: &[u16], dst: &mut [u8], cshift: u32, shift: u32) -> usize {
    use std::arch::x86_64::*;
    let (cs, sh) = (
        _mm_cvtsi32_si128(cshift as i32),
        _mm_cvtsi32_si128(shift as i32),
    );
    let round = _mm_set1_epi16(1 << (shift - 1));
    let n = src.len() / 16 * 16;
    for i in (0..n).step_by(16) {
        let conv = |v: __m128i| _mm_srl_epi16(_mm_adds_epu16(_mm_srl_epi16(v, cs), round), sh);
        let a = conv(_mm_loadu_si128(src.as_ptr().add(i).cast()));
        let b = conv(_mm_loadu_si128(src.as_ptr().add(i + 8).cast()));
        _mm_storeu_si128(dst.as_mut_ptr().add(i).cast(), _mm_packus_epi16(a, b));
    }
    n
}

/// 32 画素ずつ。256 bit の詰め込みは 128 bit ごとに交互になるため、並べ直す。
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn narrow_avx2(src: &[u16], dst: &mut [u8], cshift: u32, shift: u32) -> usize {
    use std::arch::x86_64::*;
    let (cs, sh) = (
        _mm_cvtsi32_si128(cshift as i32),
        _mm_cvtsi32_si128(shift as i32),
    );
    let round = _mm256_set1_epi16(1 << (shift - 1));
    let n = src.len() / 32 * 32;
    for i in (0..n).step_by(32) {
        let a = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let b = _mm256_loadu_si256(src.as_ptr().add(i + 16).cast());
        let a = _mm256_srl_epi16(_mm256_adds_epu16(_mm256_srl_epi16(a, cs), round), sh);
        let b = _mm256_srl_epi16(_mm256_adds_epu16(_mm256_srl_epi16(b, cs), round), sh);
        let packed = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packus_epi16(a, b));
        _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), packed);
    }
    n
}

/// 32 画素ずつ。符号なし飽和の詰め込み (vpmovuswb) で 255 に止める。
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn narrow_avx512(src: &[u16], dst: &mut [u8], cshift: u32, shift: u32) -> usize {
    use std::arch::x86_64::*;
    let (cs, sh) = (
        _mm_cvtsi32_si128(cshift as i32),
        _mm_cvtsi32_si128(shift as i32),
    );
    let round = _mm512_set1_epi16(1 << (shift - 1));
    let n = src.len() / 32 * 32;
    for i in (0..n).step_by(32) {
        let v = _mm512_loadu_si512(src.as_ptr().add(i).cast());
        let v = _mm512_srl_epi16(_mm512_adds_epu16(_mm512_srl_epi16(v, cs), round), sh);
        _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), _mm512_cvtusepi16_epi8(v));
    }
    n
}

/// §6.1 shrink ratio: s = ceil(w16 / 1920) with w16 = floor(width/16)*16
/// (<= 1920 gives s = 1).
pub fn scale_factor(width: usize) -> usize {
    let w16 = (width / 16) * 16;
    if w16 == 0 {
        return 1;
    }
    w16.div_ceil(1920)
}

/// §6.1 box-average downscale, deterministic integer arithmetic.
/// dst size is floor(w16/s) x floor(h16/s); leftover right/bottom pixels dropped.
/// Returns an image whose width/height are the mvec `lx`/`ly` inputs (§6.1).
pub fn downscale(src: &Luma, s: usize) -> Luma {
    let w16 = (src.width / 16) * 16;
    let h16 = (src.height / 16) * 16;
    if s <= 1 {
        // s = 1 is the reference-equivalent input; crop to w16/h16 boundary
        // exactly as larger scales do (mvec reads lx x ly only)
        let mut data = vec![0u8; w16 * h16];
        for y in 0..h16 {
            let row = &src.data[y * src.width..y * src.width + w16];
            data[y * w16..y * w16 + w16].copy_from_slice(row);
        }
        return Luma {
            width: w16,
            height: h16,
            data,
        };
    }
    let dw = w16 / s;
    let dh = h16 / s;
    let half = (s * s) / 2;
    let mut data = vec![0u8; dw * dh];
    for y in 0..dh {
        for x in 0..dw {
            let mut acc: u32 = 0;
            for dy in 0..s {
                let sy = y * s + dy;
                let row = &src.data[sy * src.width..];
                for dx in 0..s {
                    acc += row[x * s + dx] as u32;
                }
            }
            data[y * dw + x] = ((acc + half as u32) / (s * s) as u32) as u8;
        }
    }
    Luma {
        width: dw,
        height: dh,
        data,
    }
}
