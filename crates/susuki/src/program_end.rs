//! 番組表の終了時刻を使い、最後の CM の後にある番組自身の終わりを本編に戻す
//! (Susuki 独自の拡張。判定器の動作は変えず、判定後の残す区間だけを直す)。
//!
//! 判定器はロゴなしのとき、録画の末尾にある短い区間を「CM の続き」(次の番組の頭) として
//! 切る。録画は番組の終了直後に終わることが多く、その区間は番組のエンディングであることが
//! 多い。判定器が CM の単位と見なさなかった末尾の区間のうち、番組の終了時刻より前の部分を
//! 本編に戻す。

use susuki_core::jls::dataset_search::{
    SCP_AR_N_AUNIT, SCP_AR_N_BUNIT, SCP_AR_N_OTHER, SCP_AR_N_UNIT,
};

/// 番組の終了時刻の直前で、本編に戻さない幅 (秒)。番組表と放送の数秒のずれを見込む。
const END_MARGIN_SEC: f64 = 10.0;

/// 最後の CM の後にあり、番組の終了時刻より前にある「CM の単位でない」区間を返す。
///
/// Args:
///     segments: 判定器の区間 (先頭フレーム、終端を含まない終わりのフレーム、構成の種類)。時刻順。
///     program_end: 番組の終了位置 (映像フレーム軸)。
///     fps_num / fps_den: 名目フレームレート。
///     total: 総フレーム数。
///
/// Returns:
///     本編に戻す範囲 (半開区間、時刻順)。
pub fn tail_keep_ranges(
    segments: &[(i64, i64, i32)],
    program_end: i64,
    fps_num: i64,
    fps_den: i64,
    total: i64,
) -> Vec<(i64, i64)> {
    let margin = (END_MARGIN_SEC * fps_num as f64 / fps_den as f64).round() as i64;
    let is_cm = |arstat: i32| matches!(arstat, SCP_AR_N_UNIT | SCP_AR_N_AUNIT | SCP_AR_N_BUNIT);
    // 最後の CM の単位より後ろだけを見る。CM がなければ録画全体が対象になるため、
    // 先頭側の区間 (前の番組の終わり) を戻さないよう、後半に始まる区間に限る。
    let first = segments
        .iter()
        .rposition(|&(_, _, arstat)| is_cm(arstat))
        .map_or(0, |i| i + 1);
    segments[first..]
        .iter()
        .filter(|&&(s, _, arstat)| {
            arstat == SCP_AR_N_OTHER && s >= total / 2 && s < program_end - margin
        })
        .map(|&(s, e, _)| (s, e.min(program_end)))
        .collect()
}

/// 残す区間に範囲を足し、重なりと隣接をまとめる。
pub fn union(keep: &[(i64, i64)], add: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut all: Vec<(i64, i64)> = keep.iter().chain(add).copied().collect();
    all.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (s, e) in all {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}
