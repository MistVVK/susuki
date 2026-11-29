//! 単独で入る長い CM (60〜180 秒) を、完全な無音の区切りから見つけて補正する
//! (Susuki 独自の拡張。判定器の動作は変えず、判定後の残す区間だけを直す)。
//!
//! 判定器はロゴなしのとき、60 秒を超える構成を CM にしない (本編の場面を守るため)。
//! CM の素材は前後に完全な無音 (デジタル無音) を持つので、CM のつなぎ目には約 1 秒の
//! 完全な無音ができる。番組の静かな場面には会場の音などが残るため、この水準にならない。
//! 完全な無音の中の場面転換を区切りとし、間がちょうど 15 秒の倍数の区間を CM とみなす。

/// 区切りとして使う完全な無音の長さ (秒)。長すぎる無音は番組の演出とみなす。
const BOUNDARY_SILENCE_MIN_SEC: f64 = 0.4;
const BOUNDARY_SILENCE_MAX_SEC: f64 = 2.0;
/// 無音と場面転換を対応づける許容差 (秒)。
const CUT_MARGIN_SEC: f64 = 0.2;
/// CM の長さの単位と許容差 (秒)。CM の素材の長さは正確なので狭く取る。
const CM_UNIT_SEC: f64 = 15.0;
const CM_UNIT_TOLERANCE_SEC: f64 = 0.05;
/// 単独の長い CM とみなす長さ (15 秒の単位数)。
const LONG_UNITS_MIN: i64 = 4;
const UNITS_MAX: i64 = 12;
/// 区間の中に 15 秒刻みの区切りがあれば、複数の CM の並び (判定器が扱う) とみなす。
const INNER_SILENCE_MIN_SEC: f64 = 0.5;
const INNER_GRID_TOLERANCE_SEC: f64 = 0.15;
/// 録画の先頭・末尾からこの範囲は補正しない (秒)。OP・ED・予告が長さの揃った区間を作るため。
const EDGE_SEC: f64 = 180.0;

/// 単独の長い CM と、それに隣り合う 15 秒の倍数の区間を返す。
///
/// Args:
///     silences: 完全な無音の区間 (映像フレーム軸、半開区間)。時刻順。
///     cuts: 場面転換の位置と、静止した場面かどうか (判定器の入力と同じ候補)。
///     keep: 判定器が残す区間 (半開区間)。
///     fps_num / fps_den: 名目フレームレート。
///     total: 総フレーム数。
///
/// Returns:
///     CM として扱う範囲 (半開区間、時刻順)。
pub fn long_cm_ranges(
    silences: &[(i64, i64)],
    cuts: &[(i64, bool)],
    keep: &[(i64, i64)],
    fps_num: i64,
    fps_den: i64,
    total: i64,
) -> Vec<(i64, i64)> {
    let sec = |f: i64| f as f64 * fps_den as f64 / fps_num as f64;
    let margin = (CUT_MARGIN_SEC * fps_num as f64 / fps_den as f64).round() as i64;

    // 区切り: 長さが範囲内の完全な無音のうち、中 (前後の許容差を含む) に場面転換があるもの。
    // 無音の中央に最も近い場面転換の位置を区切りとする。
    let mut points: Vec<i64> = Vec::new();
    for &(s, e) in silences {
        let len = sec(e - s);
        if !(BOUNDARY_SILENCE_MIN_SEC..=BOUNDARY_SILENCE_MAX_SEC).contains(&len) {
            continue;
        }
        let mid = (s + e) / 2;
        let cut = cuts
            .iter()
            .filter(|(pos, still)| !still && s - margin <= *pos && *pos <= e + margin)
            .min_by_key(|(pos, _)| (pos - mid).abs());
        if let Some(&(pos, _)) = cut {
            points.push(pos);
        }
    }
    points.sort_unstable();
    points.dedup();
    // 区間の中の 15 秒刻みの区切りを探すための無音の中央
    let inner_marks: Vec<i64> = silences
        .iter()
        .filter(|(s, e)| sec(e - s) >= INNER_SILENCE_MIN_SEC)
        .map(|(s, e)| (s + e) / 2)
        .collect();

    // 15 秒の倍数の長さで、中に 15 秒刻みの区切りがなく、先頭・末尾から離れた区間か。
    let unit_ok = |a: i64, b: i64, units_min: i64| {
        let len = sec(b - a);
        let units = (len / CM_UNIT_SEC).round() as i64;
        let grid = |m: i64| {
            let pos = sec(m - a) / CM_UNIT_SEC;
            (pos - pos.round()).abs() * CM_UNIT_SEC < INNER_GRID_TOLERANCE_SEC
        };
        (units_min..=UNITS_MAX).contains(&units)
            && (len - units as f64 * CM_UNIT_SEC).abs() <= CM_UNIT_TOLERANCE_SEC
            && sec(a) >= EDGE_SEC
            && sec(total - b) >= EDGE_SEC
            && !inner_marks
                .iter()
                .any(|&m| sec(m - a) > 1.0 && sec(b - m) > 1.0 && grid(m))
    };
    let overlaps =
        |(a, b): (i64, i64), ranges: &[(i64, i64)]| ranges.iter().any(|&(s, e)| s < b && a < e);

    // 判定器が本編とした単独の長い CM
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (i, &a) in points.iter().enumerate() {
        for &b in &points[i + 1..] {
            if unit_ok(a, b, LONG_UNITS_MIN) && overlaps((a, b), keep) && !overlaps((a, b), &out) {
                out.push((a, b));
            }
        }
    }
    // 長い CM に隣り合う 15 秒の倍数の区間は、同じ CM の並びとして加える
    let mut changed = !out.is_empty();
    while changed {
        changed = false;
        for (a, b) in out.clone() {
            for &c in &points {
                let unit = if c > b {
                    (b, c)
                } else if c < a {
                    (c, a)
                } else {
                    continue;
                };
                if unit_ok(unit.0, unit.1, 1) && !overlaps(unit, &out) {
                    out.push(unit);
                    changed = true;
                }
            }
        }
    }
    out.sort_unstable();
    out
}
