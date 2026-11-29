//! mvec の 16x8 ブロック演算 (SAD と avgdist) の SIMD 版。
//!
//! 参照実装 (chapter_exe) は SSE2 の `_mm_sad_epu8` で書かれており、Susuki の移植は
//! 同じ整数演算をスカラーで行う。ここでは同じ演算を SIMD で行い、結果は整数演算として
//! スカラー版と完全に一致する。
//!
//! 命令セットの選び方 (llvm-mca の見積もりと Zen 2 での実測による):
//! - SAD は 1 行 16 バイトの読み込みが律速で、AVX2 / AVX-512 で 2〜4 行を 1 本にまとめる
//!   並べ替えの分だけ遅くなる (Zen 2 / Alder Lake / Sapphire Rapids / Zen 4 のどれでも)。
//!   SSE2 だけを使う。
//! - avgdist は AVX2 で Alder Lake 以降が速くなる (Zen 2 では同等)。AVX-512 は
//!   Sapphire Rapids でわずかに速く Zen 4 で遅いため使わない。画素の和を VNNI (vpdpbusd)
//!   で取る版も試したが、vpsadbw より速くならなかった。

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// 1 ブロックの行数 (FIELD_PICTURE のブロック高さ)。
pub const ROWS: usize = 8;
/// 1 ブロックの幅 (バイト)。
pub const WIDTH: usize = 16;

/// 実行時に使う命令セット。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// x86_64 の基本命令 (SSE2)。x86_64 以外ではスカラー。
    Base,
    Avx2,
}

/// この CPU で使える命令セット (最初の呼び出しで調べて覚える)。
pub fn level() -> Level {
    static LEVEL: std::sync::OnceLock<Level> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            return Level::Avx2;
        }
        Level::Base
    })
}

/// 16x8 ブロックが画像の範囲に収まるか。
pub fn block_in_bounds(img: &[u8], off: usize, stride: usize) -> bool {
    off.checked_add((ROWS - 1) * stride + WIDTH)
        .is_some_and(|end| end <= img.len())
}

/// 2 つの 16x8 ブロックの差の絶対値の和。
///
/// Args:
///     a / b: 画像。
///     ao / bo: ブロックの先頭のバイト位置。
///     stride: 行の間隔 (バイト)。
///
/// Returns:
///     差の絶対値の和。範囲外のブロックは呼び出し側で除くこと (範囲外なら panic)。
pub fn sad_16x8(a: &[u8], ao: usize, b: &[u8], bo: usize, stride: usize) -> u32 {
    assert!(block_in_bounds(a, ao, stride) && block_in_bounds(b, bo, stride));
    #[cfg(target_arch = "x86_64")]
    // SAFETY: 両ブロックが範囲内であることを上で確かめた。SSE2 は x86_64 の基本命令。
    unsafe {
        sad_sse2(a.as_ptr().add(ao), b.as_ptr().add(bo), stride)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        (0..ROWS)
            .map(|i| {
                let (ra, rb) = (
                    &a[ao + i * stride..][..WIDTH],
                    &b[bo + i * stride..][..WIDTH],
                );
                ra.iter()
                    .zip(rb)
                    .map(|(x, y)| x.abs_diff(*y) as u32)
                    .sum::<u32>()
            })
            .sum()
    }
}

/// 16x8 ブロックの平均 (四捨五入、下位 8 bit) と、平均との差の絶対値の和 (mvec の avgdist)。
///
/// Returns:
///     (平均との差の絶対値の和, 平均)。範囲外のブロックは panic。
pub fn avgdist_16x8(src: &[u8], off: usize, stride: usize, level: Level) -> (u32, u32) {
    assert!(block_in_bounds(src, off, stride));
    #[cfg(target_arch = "x86_64")]
    // SAFETY: ブロックが範囲内であることを上で確かめた。命令セットは level() で確かめた。
    unsafe {
        let p = src.as_ptr().add(off);
        match level {
            Level::Avx2 => avgdist_avx2(p, stride),
            Level::Base => avgdist_sse2(p, stride),
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = level;
        let rows = || (0..ROWS).flat_map(|i| src[off + i * stride..][..WIDTH].iter());
        let sum: u32 = rows().map(|&v| v as u32).sum();
        let avg = average(sum);
        (rows().map(|&v| (v as u32).abs_diff(avg)).sum(), avg)
    }
}

/// 128 画素の和から、四捨五入した平均の下位 8 bit を求める (参照の d_avg)。
fn average(sum: u32) -> u32 {
    let n = (ROWS * WIDTH) as u32;
    ((sum + n / 2) / n) & 0xFF
}

// ---- SSE2: 1 行 (16 バイト) ずつ _mm_sad_epu8 で足す ----

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn hsum_sse2(acc: __m128i) -> u32 {
    _mm_cvtsi128_si64(_mm_add_epi64(acc, _mm_unpackhi_epi64(acc, acc))) as u32
}

#[cfg(target_arch = "x86_64")]
unsafe fn sad_sse2(a: *const u8, b: *const u8, stride: usize) -> u32 {
    let mut acc = _mm_setzero_si128();
    for i in 0..ROWS {
        let x = _mm_loadu_si128(a.add(i * stride).cast());
        let y = _mm_loadu_si128(b.add(i * stride).cast());
        acc = _mm_add_epi64(acc, _mm_sad_epu8(x, y));
    }
    hsum_sse2(acc)
}

#[cfg(target_arch = "x86_64")]
unsafe fn avgdist_sse2(p: *const u8, stride: usize) -> (u32, u32) {
    let zero = _mm_setzero_si128();
    let mut rows = [zero; ROWS];
    let mut sum = zero;
    for (i, row) in rows.iter_mut().enumerate() {
        *row = _mm_loadu_si128(p.add(i * stride).cast());
        // 0 との差の絶対値の和 = 画素の和
        sum = _mm_add_epi64(sum, _mm_sad_epu8(*row, zero));
    }
    let avg = average(hsum_sse2(sum));
    // 平均を並べた値との差の絶対値の和 = 平均との差の絶対値の和
    let splat = _mm_set1_epi8(avg as u8 as i8);
    let mut dev = zero;
    for row in rows {
        dev = _mm_add_epi64(dev, _mm_sad_epu8(row, splat));
    }
    (hsum_sse2(dev), avg)
}

// ---- AVX2: 2 行を 1 本の 256 bit にまとめる ----
// target_feature の関数ではクロージャに命令セットが引き継がれない場合があるため、ループで書く。

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn load2_avx2(p: *const u8, stride: usize, i: usize) -> __m256i {
    let lo = _mm_loadu_si128(p.add(i * stride).cast());
    let hi = _mm_loadu_si128(p.add((i + 1) * stride).cast());
    _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(lo), hi)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hsum_avx2(acc: __m256i) -> u32 {
    let x = _mm_add_epi64(
        _mm256_castsi256_si128(acc),
        _mm256_extracti128_si256::<1>(acc),
    );
    hsum_sse2(x)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avgdist_avx2(p: *const u8, stride: usize) -> (u32, u32) {
    let zero = _mm256_setzero_si256();
    let mut rows = [zero; ROWS / 2];
    let mut sum = zero;
    for (i, row) in rows.iter_mut().enumerate() {
        *row = load2_avx2(p, stride, i * 2);
        sum = _mm256_add_epi64(sum, _mm256_sad_epu8(*row, zero));
    }
    let avg = average(hsum_avx2(sum));
    let splat = _mm256_set1_epi8(avg as u8 as i8);
    let mut dev = zero;
    for row in rows {
        dev = _mm256_add_epi64(dev, _mm256_sad_epu8(row, splat));
    }
    (hsum_avx2(dev), avg)
}
