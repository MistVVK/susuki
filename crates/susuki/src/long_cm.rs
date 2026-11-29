//! 判定器が見逃す単独の CM (30〜180 秒) を、完全な無音の区切りから見つけて補正する
//! (Susuki 独自の拡張。判定器の動作は変えず、判定後の残す区間だけを直す)。
//!
//! 判定器はロゴなしのとき、60 秒を超える構成を CM にせず、単独の 30〜60 秒の構成も
//! 見逃すことがある (本編の場面を守るため)。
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
/// 単独の CM とみなす長さ (15 秒の単位数)。
const LONG_UNITS_MIN: i64 = 2;
const UNITS_MAX: i64 = 12;
/// 区間の中に 15 秒刻みの区切りがあれば、複数の CM の並び (判定器が扱う) とみなす。
const INNER_SILENCE_MIN_SEC: f64 = 0.5;
const INNER_GRID_TOLERANCE_SEC: f64 = 0.15;
/// 録画の先頭・末尾からこの範囲は補正しない (秒)。OP・ED・予告が長さの揃った区間を作るため。
const EDGE_SEC: f64 = 180.0;
/// 番組の終了位置の手前で、番組の終わりとみなす幅 (秒)。番組表と放送のずれを見込む。
const PROGRAM_END_MARGIN_SEC: f64 = 10.0;
/// 末尾の長い CM の後ろに続く本編の最短の長さ (秒)。
const TAIL_MAIN_MIN_SEC: f64 = 30.0;
/// 番組の終了位置で終わる CM: 終了位置との許容差、単位数の上限 (120 秒。それより長いと
/// ドラマのエンディングと区別できない)、手前の本編の最短の長さ。
const END_UNIT_TOLERANCE_SEC: f64 = 2.0;
const END_UNITS_MAX: i64 = 8;
const END_UNIT_MAIN_BEFORE_SEC: f64 = 60.0;
/// アニメの OP・ED の長さ (15 秒の単位数)。
const ANIME_SONG_UNITS: i64 = 6;

/// 長い CM の補正の追加の手がかり。
#[derive(Debug, Clone, Copy, Default)]
pub struct LongCmHints {
    /// 番組の終了位置 (映像フレーム軸)。あれば末尾の補正も行う。
    pub program_end: Option<i64>,
    /// 90 秒ちょうどの区間を CM にしない (アニメの OP・ED と区別できないため)。
    pub skip_90s: bool,
}

/// 単独の長い CM と、それに隣り合う 15 秒の倍数の区間を返す。
///
/// Args:
///     silences: 完全な無音の区間 (映像フレーム軸、半開区間)。時刻順。
///     cuts: 場面転換の位置と、静止した場面かどうか (判定器の入力と同じ候補)。
///     keep: 判定器が残す区間 (半開区間)。
///     fps_num / fps_den: 名目フレームレート。
///     total: 総フレーム数。
///     hints: 番組の終了位置と、90 秒の区間の扱い。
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
    hints: LongCmHints,
) -> Vec<(i64, i64)> {
    let frames = |sec: f64| (sec * fps_num as f64 / fps_den as f64).round() as i64;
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

    // 長さが単位数 units_min..=units_max の 15 秒の倍数で、中に 15 秒刻みの区切りがない区間か
    let shaped = |a: i64, b: i64, units_min: i64, units_max: i64| {
        let len = sec(b - a);
        let units = (len / CM_UNIT_SEC).round() as i64;
        let grid = |m: i64| {
            let pos = sec(m - a) / CM_UNIT_SEC;
            (pos - pos.round()).abs() * CM_UNIT_SEC < INNER_GRID_TOLERANCE_SEC
        };
        (units_min..=units_max).contains(&units)
            && !(hints.skip_90s && units == ANIME_SONG_UNITS)
            && (len - units as f64 * CM_UNIT_SEC).abs() <= CM_UNIT_TOLERANCE_SEC
            && !inner_marks
                .iter()
                .any(|&m| sec(m - a) > 1.0 && sec(b - m) > 1.0 && grid(m))
    };
    // 先頭・末尾から離れた区間か。末尾に近くても、後ろが番組の終わりまで本編なら認める
    // (末尾の ED・予告の後ろは CM になるが、CM の後ろに本編が番組の終わりまで続く形は CM の挿入)。
    let in_middle = |a: i64, b: i64, tail_ok: bool| {
        sec(a) >= EDGE_SEC && (sec(total - b) >= EDGE_SEC || tail_ok)
    };
    let overlaps =
        |(a, b): (i64, i64), ranges: &[(i64, i64)]| ranges.iter().any(|&(s, e)| s < b && a < e);
    let covered = |a: i64, b: i64| keep.iter().any(|&(s, e)| s <= a && b <= e);
    let tail_main = |b: i64| {
        hints.program_end.is_some_and(|end| {
            let stop = end - frames(PROGRAM_END_MARGIN_SEC);
            stop - b >= frames(TAIL_MAIN_MIN_SEC) && covered(b, stop)
        })
    };

    // 判定器が本編とした単独の長い CM
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (i, &a) in points.iter().enumerate() {
        for &b in &points[i + 1..] {
            if shaped(a, b, LONG_UNITS_MIN, UNITS_MAX)
                && in_middle(a, b, tail_main(b))
                && overlaps((a, b), keep)
                && !overlaps((a, b), &out)
            {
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
                if shaped(unit.0, unit.1, 1, UNITS_MAX)
                    && in_middle(unit.0, unit.1, false)
                    && !overlaps(unit, &out)
                {
                    out.push(unit);
                    changed = true;
                }
            }
        }
    }
    // 番組の終了位置ちょうどで終わる 15〜120 秒の単独の区間は、番組の最後の CM とする
    // (判定器はロゴなしのとき、これを予告として残す)。手前に本編が続いていること。
    if let Some(end) = hints.program_end {
        let tolerance = frames(END_UNIT_TOLERANCE_SEC);
        for &b in points.iter().filter(|&&b| (b - end).abs() <= tolerance) {
            for &a in points.iter().filter(|&&a| a < b) {
                let unit = (a, b);
                if shaped(a, b, 1, END_UNITS_MAX)
                    && covered(a - frames(END_UNIT_MAIN_BEFORE_SEC), a)
                    && !overlaps(unit, &out)
                {
                    out.push(unit);
                }
            }
        }
    }
    out.sort_unstable();
    out
}
