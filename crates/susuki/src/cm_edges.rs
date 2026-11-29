//! 判定器が CM の並びの端に加えた本編の区間を、完全な無音の有無で見分けて戻す
//! (Susuki 独自の拡張。判定器の動作は変えず、判定後の残す区間だけを直す)。
//!
//! CM の素材は前後に完全な無音を持つので、CM の単位の境界にはほぼ必ず完全な無音がある
//! (評価した 230 単位の全部)。判定器はロゴなしのとき、CM の並びの直前・直後にある
//! 15 秒の倍数の本編の区間を CM の続きとして切ることがある。並びの外側の境界に完全な
//! 無音がなければ、その端の単位は CM ではないとして本編に戻す。並びの内側の境界
//! (1 本の CM を判定器が分けた所) は無音がなくても戻さない。

use susuki_core::jls::dataset_search::{SCP_AR_N_AUNIT, SCP_AR_N_BUNIT, SCP_AR_N_UNIT};

/// 境界と完全な無音を対応づける許容差 (秒)。
const SILENCE_MARGIN_SEC: f64 = 0.3;
/// この割合以上の CM の単位の両端に完全な無音があるときだけ補正する。完全な無音が
/// 出ない入力 (音声の加工など) で、CM を全部戻してしまわないため。
const MIN_SILENT_UNIT_RATIO: f64 = 0.8;

/// 本編に戻す CM の単位を返す。
///
/// Args:
///     segments: 判定器の区間 (先頭フレーム、終端を含まない終わりのフレーム、構成の種類)。時刻順。
///     silences: 完全な無音の区間 (映像フレーム軸、半開区間)。
///     fps_num / fps_den: 名目フレームレート。
///
/// Returns:
///     本編に戻す範囲 (半開区間、時刻順)。
pub fn edge_keep_ranges(
    segments: &[(i64, i64, i32)],
    silences: &[(i64, i64)],
    fps_num: i64,
    fps_den: i64,
) -> Vec<(i64, i64)> {
    let margin = (SILENCE_MARGIN_SEC * fps_num as f64 / fps_den as f64).round() as i64;
    let silent = |f: i64| {
        silences
            .iter()
            .any(|&(s, e)| s - margin <= f && f <= e + margin)
    };
    let units: Vec<(i64, i64)> = segments
        .iter()
        .filter(|&&(_, _, arstat)| {
            matches!(arstat, SCP_AR_N_UNIT | SCP_AR_N_AUNIT | SCP_AR_N_BUNIT)
        })
        .map(|&(s, e, _)| (s, e))
        .collect();
    let silent_units = units
        .iter()
        .filter(|&&(s, e)| silent(s) && silent(e))
        .count();
    if units.is_empty() || (silent_units as f64) < MIN_SILENT_UNIT_RATIO * units.len() as f64 {
        return Vec::new();
    }
    // 隣り合う CM の単位をまとめて、CM の並びにする
    let mut blocks: Vec<Vec<(i64, i64)>> = Vec::new();
    for unit in units {
        match blocks.last_mut() {
            Some(block) if block.last().is_some_and(|last| last.1 == unit.0) => block.push(unit),
            _ => blocks.push(vec![unit]),
        }
    }
    let mut out = Vec::new();
    for block in blocks {
        let (first, last) = (block[0], block[block.len() - 1]);
        if !silent(first.0) {
            out.push(first);
        }
        // 1 単位だけの並びで先頭も戻した場合は、同じ単位を重ねて加えない
        if !silent(last.1) && (block.len() > 1 || silent(first.0)) {
            out.push(last);
        }
    }
    out
}
