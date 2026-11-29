//! 音声のチャンネル構成の切り替わりを使い、ロゴなしの判定で本編とされた CM を補正する
//! (Susuki 独自の拡張。判定器の動作は変えず、判定後の残す区間だけを直す)。
//!
//! 日本の放送の CM はステレオで送られる。本編が 5.1ch やモノラルの番組では、
//! 本編の途中にあるステレオの区間がほぼ CM になる。判定器は 60 秒を超える単独の CM を
//! 本編とするため、区切りが音声の切り替わりと一致するステレオの区間を CM に直す。

/// 同じチャンネル数の音声が続く区間 (映像フレーム軸、半開区間)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutRun {
    pub start: i64,
    pub end: i64,
    pub channels: u16,
}

/// CM として扱う構成のチャンネル数。
const CM_CHANNELS: u16 = 2;
/// これより短い構成はデコードの乱れとして無視する (秒)。
const MIN_RUN_SEC: f64 = 1.0;
/// 構成の切り替わりと判定器の区切りの許容差 (秒)。
const EDGE_TOLERANCE_SEC: f64 = 0.5;
/// 録画の先頭・末尾に接するとみなす距離 (秒)。音声は映像より最大 1 秒早く終わり得る。
const FILE_EDGE_SEC: f64 = 1.0;
/// CM の長さの単位と許容差 (秒)。
const CM_UNIT_SEC: f64 = 15.0;
const CM_UNIT_TOLERANCE_SEC: f64 = 1.0;

/// 短い構成を除き、隣り合う同じ構成をまとめる。
fn clean_runs(runs: &[LayoutRun], min_frames: i64) -> Vec<LayoutRun> {
    let mut out: Vec<LayoutRun> = Vec::new();
    for run in runs.iter().filter(|r| r.end - r.start >= min_frames) {
        match out.last_mut() {
            Some(last) if last.channels == run.channels => last.end = run.end,
            _ => out.push(*run),
        }
    }
    out
}

/// ステレオの区間のうち、CM として扱う範囲を返す。
///
/// Args:
///     runs: 映像フレーム軸の構成の列 (時刻順)。
///     segments: 判定器の区間 (先頭フレーム、終端を含まない終わりのフレーム)。時刻順。
///     keep: 判定器が残す区間 (半開区間)。
///     fps_num / fps_den: 名目フレームレート。
///     total: 総フレーム数。
///
/// Returns:
///     CM として扱う範囲 (半開区間、時刻順)。補正しない場合は空。
pub fn stereo_cm_ranges(
    runs: &[LayoutRun],
    segments: &[(i64, i64)],
    keep: &[(i64, i64)],
    fps_num: i64,
    fps_den: i64,
    total: i64,
) -> Vec<(i64, i64)> {
    let frames = |sec: f64| (sec * fps_num as f64 / fps_den as f64).round() as i64;
    let seconds = |f: i64| f as f64 * fps_den as f64 / fps_num as f64;
    let runs = clean_runs(runs, frames(MIN_RUN_SEC));

    // 本編の構成は合計の長さが一番長い構成とする。本編がステレオなら手がかりにならない。
    let mut totals: Vec<(u16, i64)> = Vec::new();
    for run in &runs {
        match totals.iter_mut().find(|(c, _)| *c == run.channels) {
            Some((_, len)) => *len += run.end - run.start,
            None => totals.push((run.channels, run.end - run.start)),
        }
    }
    let Some(&(main_channels, _)) = totals.iter().max_by_key(|(_, len)| *len) else {
        return Vec::new();
    };
    if main_channels == CM_CHANNELS {
        return Vec::new();
    }

    let tolerance = frames(EDGE_TOLERANCE_SEC);
    let file_edge = frames(FILE_EDGE_SEC);
    // 判定器の区切り (区間の先頭と録画の終端) のうち、位置に最も近いものを探す。
    let boundary_near = |pos: i64| {
        segments
            .iter()
            .map(|(s, _)| *s)
            .chain(std::iter::once(total))
            .filter(|b| (b - pos).abs() <= tolerance)
            .min_by_key(|b| (b - pos).abs())
    };
    let is_kept = |(s, e): (i64, i64)| keep.iter().any(|(ks, ke)| *ks < e && s < *ke);

    let mut out = Vec::new();
    for run in runs.iter().filter(|r| r.channels == CM_CHANNELS) {
        // 構成の両端が判定器の区切りと一致すること。録画の先頭・末尾に接する端は問わない。
        let start = if run.start <= file_edge {
            Some(0)
        } else {
            boundary_near(run.start)
        };
        let end = if run.end >= total - file_edge {
            Some(total)
        } else {
            boundary_near(run.end)
        };
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        // 中の区間のうち本編とされたものは、どれも 15 秒の倍数の長さであること。
        // 本編の場面をまとめて消さないよう、CM の構成に見えない区間があれば補正しない。
        let inner: Vec<(i64, i64)> = segments
            .iter()
            .copied()
            .filter(|(s, e)| *s >= start && *e <= end)
            .filter(|seg| is_kept(*seg))
            .collect();
        let cm_like = |(s, e): (i64, i64)| {
            let sec = seconds(e - s);
            let units = (sec / CM_UNIT_SEC).round();
            units >= 1.0 && (sec - units * CM_UNIT_SEC).abs() <= CM_UNIT_TOLERANCE_SEC
        };
        if !inner.is_empty() && inner.iter().all(|seg| cm_like(*seg)) {
            out.push((start, end));
        }
    }
    out
}

/// 残す区間から CM の範囲を除く。
pub fn subtract(keep: &[(i64, i64)], cm: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for &(mut s, e) in keep {
        for &(cs, ce) in cm {
            if ce <= s || e <= cs {
                continue;
            }
            if s < cs {
                out.push((s, cs));
            }
            s = s.max(ce);
        }
        if s < e {
            out.push((s, e));
        }
    }
    out
}
