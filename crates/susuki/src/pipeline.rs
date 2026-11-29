//! Pipeline wiring (design 7.2): decode -> scene/mute analysis -> scp rows
//! -> dataset -> JLS execution -> trim generation. JSON/chapter output (§9)
//! and shared native-resolution logo detection feed the one JLS execution.

use std::path::{Path, PathBuf};

extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    #[cfg(unix)]
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
}
#[cfg(unix)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}
#[cfg(unix)]
const POLLOUT: i16 = 0x004;
/// §4.6/§8.5: the one cancel flag shared by the signal handler, decode IO,
/// the JLS loop and output generation. Set before the handlers are installed,
/// so the handler only performs an atomic load and store.
static INTERRUPT: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();
unsafe extern "C" fn on_signal(_sig: i32) {
    if let Some(f) = INTERRUPT.get() {
        f.store(true, Ordering::Relaxed);
    }
}
fn interrupt_flag() -> Arc<AtomicBool> {
    INTERRUPT
        .get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone()
}
fn interrupted() -> bool {
    INTERRUPT
        .get()
        .map(|f| f.load(Ordering::Relaxed))
        .unwrap_or(false)
}
fn install_signal_hooks() {
    let _ = interrupt_flag();
    unsafe {
        signal(2 /*SIGINT*/, on_signal as *const () as usize);
        // Windows has no SIGTERM delivery; its CRT maps Ctrl+C to SIGINT and
        // resets the handler after one delivery, so a second Ctrl+C kills.
        #[cfg(unix)]
        signal(15 /*SIGTERM*/, on_signal as *const () as usize);
    }
}
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use susuki_core::jls::cmdarg::CmdArg;
use susuki_core::jls::cmdlimit::CmdLimit;
use susuki_core::jls::cnvstr::Cnv;
use susuki_core::jls::dataset::Dataset;
use susuki_core::jls::exec::{AutoCtx, Exec, ExecHost};
use susuki_core::jls::forbid::scan_forbidden;
use susuki_core::jls::gstate::GState;
use susuki_core::jls::input::{logos_from_records, scpos_from_records, ScpRow};
use susuki_core::jls::vars::Vars;
use susuki_core::mvec::mvec_pair;
use susuki_core::scene::{MuteDetector, SceneState};
use susuki_core::timeaxis::TimeConverter;

use crate::cli::{AnalysisBackend, AudioStreamSel, Backend, Options, StreamSel};
use susuki_decode::device::{select_auto, BackendKind, Probe};
use susuki_decode::engine::{DecoderEngine, FrameEvent, InputSpec};
use susuki_decode::frame::DecodedFrame;
use susuki_decode::luma::{downscale, scale_factor, Luma};

/// 破損した放送映像の表示順を整列する。8K 映像でも保持数を固定してメモリを制限する。
const VIDEO_REORDER_LOOKAHEAD: usize = 8;

struct Runner {
    feats: Vec<Option<susuki_core::mvec::PairFeat>>,
    prev: Option<Arc<Luma>>,
    lx: usize,
    ly: usize,
    pict_struct: i32,
    /// §6.5 Vulkan compute path (None = CPU); failures fall back per-call
    /// and record `analysis_gpu_fallback` (never an error).
    gpu: Option<susuki_core::gpu::GpuEngine>,
    offs: Vec<u32>,
    gpu_fallback: bool,
}

impl Runner {
    fn push_frame(&mut self, idx: usize, small: &Arc<Luma>) {
        // feats[0] stays None: pair_feat mirrors the reference frame-0
        // self-comparison; later frames pair (x-1, x) as §6.2.2.
        let prev = self.prev.take();
        // 共有した元の画像は lx * ly より長いため、解析する範囲に切り詰めて渡す
        let area = self.lx * self.ly;
        let feat = match prev {
            Some(p) => {
                let (cur, before) = (&small.data[..area], &p.data[..area]);
                let mut pre: Option<Vec<susuki_core::gpu::BlockStat>> = None;
                if self.gpu.is_some() {
                    let lx2 = (self.lx as i32 * self.pict_struct) as u32;
                    let bh = (16 / self.pict_struct) as u32;
                    match self
                        .gpu
                        .as_ref()
                        .unwrap()
                        .block_stats(cur, before, &self.offs, lx2, bh)
                    {
                        Some(t) => pre = Some(t),
                        None => {
                            self.gpu_fallback = true;
                            self.gpu = None;
                        }
                    }
                }
                Some(match pre {
                    Some(t) => susuki_core::mvec::mvec_pair_opt(
                        cur,
                        before,
                        self.lx,
                        self.ly,
                        5000,
                        self.pict_struct,
                        idx as i32,
                        Some(&t),
                    ),
                    None => mvec_pair(
                        cur,
                        before,
                        self.lx,
                        self.ly,
                        5000, // (100-0)*(100/FIELD_PICTURE), §6.2.2 both modes
                        self.pict_struct,
                        idx as i32,
                    ),
                })
            }
            None => None,
        };
        self.feats.push(feat);
        self.prev = Some(small.clone());
    }
}

/// ExecHost backed by CLI policy (§3.5: Echo goes to stderr as ECHO lines;
/// file-writing script commands are statically forbidden, §7.5).
struct BinHost {
    cnv: Rc<std::cell::RefCell<Cnv>>,
}

impl ExecHost for BinHost {
    fn stderr_line(&mut self, s: &[u8]) {
        let mut out = String::from_utf8_lossy(s).into_owned();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        eprint!("{}", out);
    }
    fn stdout_line(&mut self, s: &[u8]) {
        // The exec trace/echo channel is reserved: stdout carries only
        // --output-stdout results (§3.5), so route to stderr ECHO lines.
        let text = String::from_utf8_lossy(s).trim_end().to_string();
        eprintln!("ECHO\t{}", text);
    }
    fn read_script_lines(&mut self, path: &[u8]) -> Option<Vec<Vec<u8>>> {
        if path == EMBEDDED_STD_NAME {
            let mut lines: Vec<Vec<u8>> = STD_SCRIPT_BYTES
                .split(|&c| c == b'\n')
                .map(|l| l.to_vec())
                .collect();
            if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
                lines.pop();
            }
            return Some(lines);
        }
        let p = Path::new(std::str::from_utf8(path).ok()?);
        let data = std::fs::read(p).ok()?;
        let mut lines: Vec<Vec<u8>> = data.split(|&c| c == b'\n').map(|l| l.to_vec()).collect();
        if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
            lines.pop();
        }
        Some(lines)
    }
    fn file_exists(&mut self, path: &[u8]) -> bool {
        match std::str::from_utf8(path) {
            Ok(p) => std::fs::metadata(Path::new(p))
                .map(|m| m.is_file())
                .unwrap_or(false),
            Err(_) => false,
        }
    }
    fn env_var(&mut self, _name: &[u8]) -> Option<Vec<u8>> {
        None
    }
    fn file_open(&mut self, _name: &[u8], _append: bool) -> bool {
        false
    }
    fn file_close(&mut self) {}
    fn file_output(&mut self, s: &[u8]) {
        for line in s.split(|&c| c == b'\n') {
            if line.is_empty() {
                continue;
            }
            eprintln!("ECHO\t{}", String::from_utf8_lossy(line));
        }
    }
    fn reform_adjust(&mut self, ctx: &mut AutoCtx) {
        susuki_core::jls::reform_data::adjust_data(ctx.ds, &self.cnv.borrow());
    }
    fn auto_script(
        &mut self,
        ctx: &mut AutoCtx,
        arg: &mut CmdArg,
        lim: &mut CmdLimit,
        setup_only: bool,
    ) -> bool {
        susuki_core::jls::autoexec::start_cmd(ctx.ds, &self.cnv.borrow(), arg, lim, setup_only)
    }
    fn display_logo_scp(&mut self) {}
    fn interrupted(&mut self) -> bool {
        interrupted()
    }
}

/// §9.5: cancel before output generation starts -> no outputs, exit 130
fn interrupted_in_analysis() -> ExitCode {
    eprintln!("ERROR\tinterrupt\tinterrupted during analysis");
    ExitCode::from(130)
}

pub fn run(opts: &Options) -> ExitCode {
    install_signal_hooks();
    match run_inner(opts) {
        Ok(code) => code,
        Err((msg, code)) => {
            eprintln!("ERROR\tpipeline\t{}", msg);
            ExitCode::from(code)
        }
    }
}

fn spec_from_cli(opts: &Options) -> InputSpec {
    let mut spec = InputSpec {
        video_ordinal: None,
        video_abs: None,
        audio_ordinal: None,
        audio_abs: None,
        audio_none: false,
        tlv_service: opts.decode.tlv_service,
        mpegts_service: opts.decode.mpegts_service,
        tolerate_decode_errors: opts.decode.tolerate_decode_errors,
        tolerate_audio_decode_errors: opts.decode.tolerate_audio_decode_errors,
    };
    match opts.decode.video_stream {
        Some(StreamSel::Ordinal(n)) => spec.video_ordinal = Some(n),
        Some(StreamSel::AbsIndex(i)) => spec.video_abs = Some(i),
        None => {}
    }
    match &opts.decode.audio_stream {
        Some(AudioStreamSel::None) => spec.audio_none = true,
        Some(AudioStreamSel::Sel(StreamSel::Ordinal(n))) => spec.audio_ordinal = Some(*n),
        Some(AudioStreamSel::Sel(StreamSel::AbsIndex(i))) => spec.audio_abs = Some(*i),
        None => {}
    }
    spec
}

fn ms_of(cnv: &Cnv, f: i32) -> i32 {
    cnv.tc.get_msec_from_frm(f as i64) as i32
}

fn scan_script_forbidden(script: &Path, fps_num: i64, fps_den: i64) -> bool {
    let Ok(text) = std::fs::read(script) else {
        return false;
    };
    let tc = match TimeConverter::new(fps_num, fps_den) {
        Ok(t) => t,
        Err(_) => return false,
    };
    let cnv = Cnv::new(tc, 0);
    let dir = script.parent().unwrap_or(Path::new(".")).to_path_buf();
    let entry: Vec<u8> = script.to_string_lossy().as_bytes().to_vec();
    let mut read_call = |cur: &[u8], arg: &[u8]| -> Option<(&'static [u8], Vec<u8>)> {
        let _ = cur;
        let p = dir.join(std::str::from_utf8(arg).ok()?);
        let body = std::fs::read(&p).ok()?;
        let canon: &'static [u8] = Box::leak(
            p.to_string_lossy()
                .into_owned()
                .into_bytes()
                .into_boxed_slice(),
        );
        Some((canon, body))
    };
    match scan_forbidden(&cnv, &entry, &text, &mut read_call) {
        Some((path, line, cmd)) => {
            eprintln!(
                "ERROR\tjudge\tforbidden command {} at {}:{}",
                String::from_utf8_lossy(cmd),
                String::from_utf8_lossy(&path),
                line
            );
            true
        }
        None => false,
    }
}

/// §7.5: script source; None means the byte-verified embedded standard script
pub enum ScriptSrc {
    Path(PathBuf),
    Embedded,
}

/// pseudo-name used to fetch the embedded script through ExecHost::read_script_lines
const EMBEDDED_STD_NAME: &[u8] = b"@EMBEDDED_STD";
const STD_SCRIPT_BYTES: &[u8] = include_bytes!("../resources/JL_標準.txt");

/// card-32 設計論点1/3/5: 解析タイムラインのフレーム枠を決める。
///
/// - `--expected-duration` 未指定なら復号済み映像フレーム数のまま (完全後方互換)。
/// - 指定時は「復号済み映像フレーム数」「期待尺から換算した枠」「音声が実際に覆った枠」
///   の最大値を採用する。期待尺を超える実データを切り捨てない (過剰延長しない) ため。
/// - 期待尺のフレーム換算はナノ秒精度の有理数に展開し i128 で ceil を取る。f64 は
///   入力受付に使い、枠の丸めを浮動小数点へ委ねない。
fn timeline_frames(
    video_frames: i64,
    expected_duration: Option<f64>,
    audio_frames: i64,
    fps_num: i64,
    fps_d: i64,
) -> Result<i64, (String, u8)> {
    let Some(expected_sec) = expected_duration else {
        return Ok(video_frames);
    };
    // フレームレートが不定なら期待尺換算は行わず、既存の TimeConverter 失敗 (終了コード4) に委ねる。
    if fps_num <= 0 || fps_d <= 0 {
        return Ok(video_frames.max(audio_frames));
    }
    let nanos_f = expected_sec * 1_000_000_000.0;
    if !nanos_f.is_finite() || nanos_f > i128::from(i32::MAX) as f64 * 1_000_000_000.0 {
        return Err((
            "--expected-duration is beyond the supported frame axis".to_string(),
            2u8,
        ));
    }
    let nanos = nanos_f.round() as i128;
    let numerator = nanos * i128::from(fps_num);
    let denominator = i128::from(fps_d) * 1_000_000_000i128;
    let remainder = numerator % denominator;
    let frames = numerator.div_euclid(denominator) + i128::from(remainder != 0);
    if frames > i128::from(i32::MAX) {
        return Err((
            "--expected-duration exceeds the supported frame count".to_string(),
            2u8,
        ));
    }
    Ok(video_frames.max(frames as i64).max(audio_frames))
}

fn run_inner(opts: &Options) -> Result<ExitCode, (String, u8)> {
    let mut logos = crate::logo::LogoRunner::new(&opts.logo)?;
    // ---- script resolution + static forbid check (§7.5) ----
    let script: ScriptSrc = match &opts.judge.script {
        Some(p) => {
            let pb = p.clone();
            if !pb.is_file() {
                eprintln!("ERROR\tjudge\tcannot open script");
                return Ok(ExitCode::from(3));
            }
            ScriptSrc::Path(pb)
        }
        None => ScriptSrc::Embedded,
    };

    // ---- decode ----
    // §4.2/§4.3: explicit nvdec/vaapi/d3d11va uses the reference selection; device
    // absence or init failure exits 5 either way (§3.6), with no CPU fallback.
    let kind = match opts.decode.backend {
        Backend::Auto => {
            let probe = Probe::new();
            select_auto(&probe, opts.decode.device.as_deref())
                .map_err(|e| (format!("device selection failed: {:?}", e), e.exit_code()))?
                .0
        }
        Backend::Cpu => BackendKind::Cpu,
        Backend::Nvdec => BackendKind::Nvdec,
        Backend::Vaapi => BackendKind::Vaapi,
        Backend::D3d11va => BackendKind::D3d11va,
    };
    let interrupt = interrupt_flag();
    let mut engine = match DecoderEngine::open(
        &opts.input,
        &spec_from_cli(opts),
        Some(kind),
        opts.decode.device.as_deref(),
        interrupt.clone(),
    ) {
        Ok(e) => e,
        Err(susuki_decode::error::DecodeError::Interrupted) => return Ok(interrupted_in_analysis()),
        Err(e) => return Err((format!("decode open failed: {:?}", e), e.exit_code())),
    };

    let info = engine.info.clone();
    if info.width <= 0 || info.height <= 0 {
        return Err(("no usable video stream".to_string(), 4u8));
    }
    // §7.5 forbid scan needs the input framerate context only for tokens;
    // scan with a nominal converter (pure text scan uses getStrItem only).
    match &script {
        // §7.5: the embedded script is hash-verified at build time and
        // contains no forbidden commands, so only --script files are scanned.
        ScriptSrc::Path(pb) => {
            if scan_script_forbidden(pb, info.fps_num, info.fps_den) {
                return Ok(ExitCode::from(6));
            }
        }
        ScriptSrc::Embedded => {}
    }

    let s = scale_factor(info.width as usize);
    // REF-CHAPTER always passes FIELD_PICTURE, including progressive input (N6).
    let pict_struct = 2;
    // §6.5/REQ-DC-006: auto/gpu try the Vulkan compute path; failure or
    // explicit cpu keeps CPU analysis (analysis-side fallback always allowed).
    // --analysis-device は解析演算のデバイスを固定する。auto でも指定デバイスを
    // 使えない場合は明示 gpu と同じ扱いにし、警告で調査可能にする。
    let explicit_gpu = matches!(opts.decode.analysis_backend, AnalysisBackend::Gpu)
        || opts.decode.analysis_device.is_some();
    let gpu_engine = match opts.decode.analysis_backend {
        AnalysisBackend::Cpu => None,
        AnalysisBackend::Auto | AnalysisBackend::Gpu => {
            match susuki_core::gpu::GpuEngine::init(opts.decode.analysis_device.as_ref()) {
                Ok(engine) => Some(engine),
                Err(failure) => {
                    // auto の GPU 不在は通常選択（CPU 決定論）のため診断も出さない。
                    if explicit_gpu {
                        eprintln!("WARN\tanalysis\t{}", failure.message());
                    }
                    None
                }
            }
        }
    };
    // 明示 gpu またはデバイス指定で利用不能はフォールバック発生（§6.5 warnings）、
    // auto の GPU 不在は通常選択（CPU 決定論）なので警告を立てない。
    let gpu_init_fallback = explicit_gpu && gpu_engine.is_none();
    let mut runner = Runner {
        feats: Vec::new(),
        prev: None,
        lx: 0,
        ly: 0,
        pict_struct,
        gpu: gpu_engine,
        offs: Vec::new(),
        gpu_fallback: gpu_init_fallback,
    };
    // Audio is reduced and consumed at its native rate; only the current
    // window peak survives, so PCM never accumulates for the whole program.
    let mut mutedet = MuteDetector::new(
        info.fps_num,
        info.fps_den,
        opts.scene.mute_threshold as i32,
        opts.scene.mute_min_frames as i32,
    );
    let mut total_frames: i64 = 0;
    let mut video_gaps: Vec<(i64, i64)> = Vec::new();
    let mut timeline = crate::timeline::Timeline::new(info.fps_num, info.fps_den);
    // 復号後の短い PTS 逆行だけを整列する。巨大な録画でも保持数を固定し、
    // この窓より深い逆行は timeline 側で失敗させて不確かな結果を公開しない。
    let mut reorder: Vec<DecodedFrame> = Vec::with_capacity(VIDEO_REORDER_LOOKAHEAD + 1);
    let mut decoder_ended = false;
    let mut last_progress = std::time::Instant::now();
    // 次の PTS が来るまで直前の画像を保持し、表示期間内の格子へ複製する。
    // 元フレーム全体を蓄積せず、音声・映像・ロゴを同じ実時間の格子で解析する。
    let mut pending_frame: Option<DecodedFrame> = None;
    // 同じ PTS の映像を識別できない間は、その格子を不明として保護する。
    let mut pending_ambiguous = false;
    let mut previous_color_epoch: Option<u64> = None;
    let mut push_video = |frame: Option<&DecodedFrame>, index: i64| {
        // 欠落区間はロゴなしや静止画と断定せず、前後の映像も比較しない。
        let Some(f) = frame else {
            logos.push_missing_frame();
            runner.feats.push(None);
            runner.prev = None;
            previous_color_epoch = None;
            return;
        };
        // 色記述が変わる境界は異なる信号条件の差を scene と誤認しない。
        // ロゴは元の各フレームから個別に評価し、音声・映像の時間軸は維持する。
        if previous_color_epoch.is_some_and(|previous| previous != f.color_epoch) {
            runner.prev = None;
        }
        previous_color_epoch = Some(f.color_epoch);
        logos.push_frame(&f.luma);
        // 縮小しない (s = 1) で幅が 16 の倍数なら、16 の倍数に切り詰めた画像は元の画像の
        // 先頭の行そのものなので、複製せずに共有する (mvec は lx * ly の範囲だけを読む)。
        let (small, lx, ly) = if s <= 1 && f.luma.width % 16 == 0 {
            (f.luma.clone(), f.luma.width, f.luma.height / 16 * 16)
        } else {
            let small = Arc::new(downscale(&f.luma, s));
            let (lx, ly) = (small.width, small.height);
            (small, lx, ly)
        };
        if runner.lx != lx || runner.ly != ly {
            // Frame pairs require the same geometry; a resolution
            // change starts a new pair context without resetting time.
            runner.prev = None;
            runner.lx = lx;
            runner.ly = ly;
            runner.offs.clear();
        }
        if runner.offs.is_empty() {
            runner.offs =
                susuki_core::mvec::block_offsets(runner.lx, runner.ly, runner.pict_struct);
        }
        runner.push_frame(index as usize, &small);
    };

    loop {
        if interrupted() {
            return Ok(interrupted_in_analysis());
        }
        let event = if decoder_ended {
            None
        } else {
            match engine.next_event() {
                Ok(ev) => ev,
                Err(susuki_decode::error::DecodeError::Interrupted) => {
                    return Ok(interrupted_in_analysis())
                }
                Err(e) => return Err((format!("decode failed: {:?}", e), e.exit_code())),
            }
        };
        let ev = match event {
            // 最大 8 フレーム先まで見て最小 PTS を出す。PTS がない映像は整列できない。
            Some(FrameEvent::Video(frame)) if opts.decode.tolerate_video_timestamp_errors => {
                if frame.pts_us.is_none() {
                    return Err(("video frame has no usable PTS".into(), 5));
                }
                reorder.push(frame);
                if reorder.len() <= VIDEO_REORDER_LOOKAHEAD {
                    continue;
                }
                let index = reorder
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, f)| f.pts_us)
                    .expect("video reorder buffer is not empty")
                    .0;
                FrameEvent::Video(reorder.remove(index))
            }
            Some(event) => event,
            // EOF では残りの映像を同じ順序で出し切ってから終端を求める。
            None => {
                decoder_ended = true;
                let Some((index, _)) = reorder.iter().enumerate().min_by_key(|(_, f)| f.pts_us)
                else {
                    break;
                };
                FrameEvent::Video(reorder.remove(index))
            }
        };
        match ev {
            FrameEvent::Video(f) => {
                // PTS の重複はどの画像が正しいか確定できない。許可時だけ保留区間を不明にする。
                if opts.decode.tolerate_video_timestamp_errors
                    && pending_frame
                        .as_ref()
                        .is_some_and(|previous| previous.pts_us == f.pts_us)
                {
                    pending_ambiguous = true;
                    continue;
                }
                let (boundary, missing_start) = timeline.video(
                    f.pts_us,
                    &mut mutedet,
                    opts.decode.tolerate_video_gaps,
                    pending_frame
                        .as_ref()
                        .and_then(|previous| previous.duration_us),
                )?;
                if pending_ambiguous && total_frames < boundary {
                    // 重複映像の区間は全部不明とする。長い欠落もここに含まれる。
                    video_gaps.push((total_frames, boundary));
                } else if let Some(start) = missing_start {
                    // 前の格子との丸めを保護し、欠落の半開区間を出力にも残す。
                    let start = start.max(total_frames).min(boundary);
                    if start < boundary {
                        video_gaps.push((start, boundary));
                    }
                }
                let advanced = total_frames < boundary;
                if let Some(previous) = &pending_frame {
                    // 同じ格子に複数の映像が来た場合、最後の映像を採用する。
                    while total_frames < boundary {
                        if interrupted() {
                            return Ok(interrupted_in_analysis());
                        }
                        // 実フレームの表示終端より後は観測不能のまま格子を進める。
                        let observed = !pending_ambiguous
                            && missing_start.is_none_or(|start| total_frames < start);
                        push_video(observed.then_some(previous), total_frames);
                        total_frames += 1;
                    }
                }
                // 同じ格子に留まった場合は不明状態を次の境界まで引き継ぐ。
                if advanced {
                    pending_ambiguous = false;
                }
                pending_frame = Some(f);
                if last_progress.elapsed().as_secs() >= 1 {
                    eprintln!("PROGRESS\tscan\t{}\t0", total_frames);
                    last_progress = std::time::Instant::now();
                }
            }
            FrameEvent::Audio(c) => timeline.audio(c, &mut mutedet)?,
        }
    }
    let last = pending_frame.ok_or_else(|| ("no video frames decoded".to_string(), 5u8))?;
    let video_end = timeline.video_end(last.duration_us)?;
    // 最後の PTS が重複した場合も、映像の終端まで不明として保護する。
    if pending_ambiguous && total_frames < video_end {
        video_gaps.push((total_frames, video_end));
    }
    // 最終映像の実際の表示期間も含め、最後の格子を生成する。
    while total_frames < video_end {
        if interrupted() {
            return Ok(interrupted_in_analysis());
        }
        push_video((!pending_ambiguous).then_some(&last), total_frames);
        total_frames += 1;
    }
    drop(push_video);
    // card-32: 以降の mute 閉塞・scene・JLS・出力はタイムライン枠を基準に動かす。
    // 未指定時は video_frames と同値なので、既存の完走ケース出力は変わらない。
    let video_frames = total_frames;
    timeline.validate_audio_end(video_frames, info.audio_stream_index.is_some())?;
    let audio_frames = i64::from(mutedet.frames_evaluated());
    let total_frames = timeline_frames(
        video_frames,
        opts.decode.expected_duration,
        audio_frames,
        info.fps_num,
        info.fps_den,
    )?;
    let lx = runner.lx;
    let ly = runner.ly;
    let feats = std::mem::take(&mut runner.feats);
    let _ = (lx, ly);

    // ---- scene / mute (§6.2) ----
    let mut scene = SceneState::new();
    let intervals = mutedet.finish(total_frames as i32);
    let deep_silences = timeline.take_deep_silences(total_frames as i32);
    for iv in &intervals {
        // card-32: mute 区間が復号済み映像の外にある (映像パケットが先に枯れた) 場合は
        // 映像特徴量が存在しない。REF の候補選択ロジックへ擬似特徴量を流すと記録が
        // 増えすぎるため、区間 1 本を 1 レコードで「映像情報なし」として登録する。
        if iv.start_fr >= video_frames as i32 {
            scene.append_video_absent_segment(iv.start_fr, iv.len);
            continue;
        }
        scene.process_segment(
            &feats,
            total_frames as i32,
            iv.start_fr,
            iv.len,
            opts.scene.mute_min_frames as i32,
            opts.scene.mute_search_gap as i32,
            opts.scene.mute_extend as i32,
        );
    }
    if intervals.is_empty() {
        eprintln!("WARN\tjudge\tno mute intervals found");
    }
    scene.append_tail(total_frames as i32);

    let logo_results = logos.finish();
    // ---- dataset + JLS entry ----
    let tc = TimeConverter::new(info.fps_num, info.fps_den)
        .map_err(|e| (format!("bad framerate: {:?}", e), 4u8))?;
    let _ = tc;
    let cnv = Rc::new(std::cell::RefCell::new(Cnv::new(tc, 0)));
    let g = GState::new();
    let mut vars = Vars::new(cnv.clone());
    vars.msg = g.msg.clone();
    vars.stop_err = g.stop_err.clone();
    let mut ds = Dataset::new();
    ds.ext_opt.frm_lastcut = opts.judge.lastcut as i32;

    // The merge entry inserts head 0; scene.records includes the n-1 tail.
    let rows: Vec<ScpRow> = scene
        .records
        .iter()
        .map(|r| ScpRow {
            msec: ms_of(&cnv.borrow(), r.pos_sc),
            msbk: ms_of(&cnv.borrow(), r.pos_bk),
            smute_s: if r.mute_start_fr < 0 {
                -1
            } else {
                ms_of(&cnv.borrow(), r.mute_start_fr)
            },
            smute_w: if r.seri < 0 {
                -1
            } else {
                ms_of(&cnv.borrow(), r.seri)
            },
            still: r.still,
        })
        .collect();
    scpos_from_records(&cnv.borrow(), &mut ds, &rows);

    // ---- logos (LogoFind + REF -oasel 0 merge; original candidate results stay separate) ----
    logos_from_records(
        &cnv.borrow(),
        &mut ds,
        &logo_results.merged.res[..logo_results.merged.num_find as usize],
    );
    if opts.logo.disabled || ds.empty_logo() {
        ds.ext_opt.flag_no_logo = 1;
    }

    // ---- exec ----
    let mut ex = Exec {
        g,
        ds,
        vars,
        host: BinHost { cnv: cnv.clone() },
        frames: Vec::new(),
        script_error: false,
    };
    // §3.7: external settings are applied before script execution
    {
        let mut toks: Vec<Vec<u8>> = Vec::new();
        toks.push(b"-flags".to_vec());
        toks.push(opts.judge.jls_flags.join(",").into_bytes());
        for (name, val) in &opts.judge.jls_sets {
            toks.push(b"-set".to_vec());
            toks.push(name.clone().into_bytes());
            toks.push(val.clone().into_bytes());
        }
        if let Some(v) = &opts.judge.cut_margin_in {
            toks.push(b"-cutmrgin".to_vec());
            toks.push(v.clone().into_bytes());
        }
        if let Some(v) = &opts.judge.cut_margin_out {
            toks.push(b"-cutmrgout".to_vec());
            toks.push(v.clone().into_bytes());
        }
        if let Some(v) = opts.judge.cut_margin_wide_in {
            toks.push(b"-cutmrgwi".to_vec());
            toks.push(v.to_string().into_bytes());
        }
        if let Some(v) = opts.judge.cut_margin_wide_out {
            toks.push(b"-cutmrgwo".to_vec());
            toks.push(v.to_string().into_bytes());
        }
        let mut i = 0usize;
        while i < toks.len() {
            let rest = (toks.len() - i) as i32;
            let s1 = toks.get(i + 1).map(|v| v.as_slice());
            let s2 = toks.get(i + 2).map(|v| v.as_slice());
            let n = ex.set_options_get_one(rest, &toks[i], s1, s2, true);
            i += if n > 0 { n as usize } else { 1 };
        }
    }
    let errnum = match &script {
        ScriptSrc::Path(pb) => ex.start_cmd(pb.to_string_lossy().as_bytes()),
        ScriptSrc::Embedded => ex.start_cmd(EMBEDDED_STD_NAME),
    };
    if errnum == 2 {
        eprintln!("ERROR\tjudge\tscript open failed");
        return Ok(ExitCode::from(3));
    }
    // flush accumulated script errors (Echo/checkErrorGlobalState paths)
    if let Some(msg) = ex.g.pop_msg_error() {
        let text = String::from_utf8_lossy(&msg).into_owned();
        for line in text.lines() {
            eprintln!("ECHO\t{}", line);
        }
    }
    if interrupted() {
        return Ok(interrupted_in_analysis());
    }
    // §3.6/§7.3: syntax, unsupported command, nesting and Call failures are
    // judge errors; the analysis fails before any output is generated
    if ex.script_error {
        eprintln!("ERROR\tjudge\tscript error");
        return Ok(ExitCode::from(6));
    }

    // ---- trim generation (§7.2 step 4) + §9 output ----
    ex.ds.output_result_trim_gen(&cnv.borrow());
    eprintln!("PROGRESS\tjudge\t{}\t{}", total_frames, total_frames);
    if interrupted() {
        return Ok(interrupted_in_analysis());
    }
    let decode_meta = DecodeMeta {
        backend: engine.backend,
        gpu_unsupported: engine.gpu_unsupported,
        fallback_reason: engine.fallback_reason.clone(),
        decode_errors_skipped: engine.decode_errors_skipped(),
        video_color_changes: engine.video_color_changes(),
        video_gaps,
        video_start_us: timeline.video_origin_us().expect("first video PTS"),
    };
    let code = write_outputs(
        opts,
        &ex,
        &cnv.borrow(),
        &info,
        &intervals,
        &scene,
        total_frames,
        &decode_meta,
        &script,
        logo_results,
        runner.gpu_fallback,
        timeline.audio_layout_runs(),
        &deep_silences,
    );
    Ok(ExitCode::from(code))
}

#[allow(clippy::too_many_arguments)]
fn write_outputs(
    opts: &Options,
    ex: &Exec<BinHost>,
    cnv: &Cnv,
    info: &susuki_decode::engine::StreamInfo,
    intervals: &[susuki_core::scene::MuteInterval],
    scene: &SceneState,
    total_frames: i64,
    decode: &DecodeMeta,
    script: &ScriptSrc,
    logo_results: crate::logo::LogoResults,
    gpu_fallback: bool,
    audio_layout_runs: Vec<crate::audio_layout::LayoutRun>,
    deep_silences: &[susuki_core::scene::MuteInterval],
) -> u8 {
    use crate::output::{self as out, OutputData};

    let mut warnings = logo_results.warnings;
    if gpu_fallback {
        // §6.5: 特徴量の GPU 計算に失敗し CPU 経路へフォールバックした
        warnings.push("analysis_gpu_fallback");
    }
    if info.audio_stream_index.is_none() {
        warnings.push("no_audio");
    }
    if logo_results.merged.num_find == 0 && !opts.logo.disabled {
        warnings.push("no_logo_detected");
    }
    if decode.decode_errors_skipped > 0 {
        warnings.push("decode_errors_skipped");
    }
    if !decode.video_gaps.is_empty() {
        warnings.push("video_frames_missing");
    }
    // ロゴ検出も signal の色記述変化をまたぐため、結果の利用者へ明示する。
    if decode.video_color_changes > 0 {
        warnings.push("video_color_configuration_changed");
    }

    let scene_changes: Vec<(i64, bool)> = {
        let mut v: Vec<(i64, bool)> = Vec::new();
        for r in &scene.records {
            // ScRecord keeps §6.2.3 frame numbers
            let frame = r.pos_sc as i64;
            if !v.iter().any(|(x, _)| *x == frame) {
                v.push((frame, r.still));
            }
        }
        v
    };

    let mut d = OutputData {
        ds: &ex.ds,
        cnv,
        total_frames,
        input_path: opts.input.to_string_lossy().into_owned(),
        format_start_us: info.format_start_us,
        video_start_us: decode.video_start_us,
        width: info.width,
        height: info.height,
        video_codec: info.video_codec.clone(),
        interlaced: info.interlaced,
        bit_depth: info.bit_depth as i64,
        video_stream_index: info.video_stream_index,
        audio_stream_index: info.audio_stream_index,
        video_stream_id: info.video_stream_id,
        audio_stream_id: info.audio_stream_id,
        tlv_service: opts.decode.tlv_service,
        mpegts_service: opts.decode.mpegts_service,
        backend: match decode.backend {
            BackendKind::Cpu => "cpu",
            BackendKind::Nvdec => "nvdec",
            BackendKind::Vaapi => "vaapi",
            BackendKind::D3d11va => "d3d11va",
        },
        device: opts.decode.device.clone(),
        gpu_unsupported: decode.gpu_unsupported,
        fallback_reason: decode.fallback_reason.clone(),
        script_name: match script {
            ScriptSrc::Path(pb) => pb.to_string_lossy().into_owned(),
            ScriptSrc::Embedded => "standard".to_string(),
        },
        mute_intervals: intervals
            .iter()
            .map(|iv| (iv.start_fr as i64, (iv.start_fr + iv.len) as i64))
            .collect(),
        scene_changes,
        missing_video_ranges: decode.video_gaps.clone(),
        audio_layout_runs,
        audio_layout_cm_ranges: Vec::new(),
        deep_silences: deep_silences
            .iter()
            .map(|iv| (iv.start_fr as i64, (iv.start_fr + iv.len) as i64))
            .collect(),
        long_cm_ranges: Vec::new(),
        program_end_frame: opts
            .judge
            .program_end
            .map(|sec| (sec * info.fps_num as f64 / info.fps_den as f64).round() as i64),
        program_end_keep_ranges: Vec::new(),
        cm_edge_keep_ranges: Vec::new(),
        logos: logo_results.entries,
        warnings,
        version: env!("CARGO_PKG_VERSION").to_string(),
    };

    let segs = out::collect_segments(&d);
    let mut keep = out::normalize_keep(cnv, &ex.ds.result_trim, total_frames);
    // ロゴなしの判定に限り、番組表の終了時刻より前にある末尾のエンディングを本編に戻す。
    // 戻した範囲も、この後の音声構成・長い CM の補正では CM にできる。
    if let (Some(program_end), true) = (d.program_end_frame, ex.ds.ext_opt.flag_no_logo > 0) {
        let tail: Vec<(i64, i64, i32)> = segs
            .iter()
            .map(|r| (r.frm_from as i64, r.frm_to as i64 + 1, r.arstat))
            .collect();
        d.program_end_keep_ranges = crate::program_end::tail_keep_ranges(
            &tail,
            program_end,
            info.fps_num,
            info.fps_den,
            total_frames,
        );
        if !d.program_end_keep_ranges.is_empty() {
            d.warnings.push("program_end_keep_applied");
            keep = crate::program_end::union(&keep, &d.program_end_keep_ranges);
        }
    }
    // ロゴなしの判定に限り、本編と異なる音声構成のステレオ区間を CM に直す。
    // ロゴがあればロゴの判定を優先し、音声構成では上書きしない。
    if opts.judge.audio_layout_cm && ex.ds.ext_opt.flag_no_logo > 0 {
        let bounds: Vec<(i64, i64)> = segs
            .iter()
            .map(|r| (r.frm_from as i64, r.frm_to as i64 + 1))
            .collect();
        d.audio_layout_cm_ranges = crate::audio_layout::stereo_cm_ranges(
            &d.audio_layout_runs,
            &bounds,
            &keep,
            info.fps_num,
            info.fps_den,
            total_frames,
        );
        if !d.audio_layout_cm_ranges.is_empty() {
            d.warnings.push("audio_layout_cm_applied");
        }
    }
    let keep = crate::audio_layout::subtract(&keep, &d.audio_layout_cm_ranges);
    // ロゴなしの判定に限り、完全な無音で区切られた単独の長い CM を CM に直す。
    if opts.judge.long_cm && ex.ds.ext_opt.flag_no_logo > 0 {
        let cuts: Vec<(i64, bool)> = scene
            .records
            .iter()
            .map(|r| (r.pos_sc as i64, r.still))
            .collect();
        d.long_cm_ranges = crate::long_cm::long_cm_ranges(
            &d.deep_silences,
            &cuts,
            &keep,
            info.fps_num,
            info.fps_den,
            total_frames,
            crate::long_cm::LongCmHints {
                program_end: d.program_end_frame,
                skip_90s: opts.judge.long_cm_skip_90s,
            },
        );
        if !d.long_cm_ranges.is_empty() {
            d.warnings.push("long_cm_applied");
        }
    }
    let keep = crate::audio_layout::subtract(&keep, &d.long_cm_ranges);
    // ロゴなしの判定に限り、CM の並びの外側の境界に完全な無音がない端の単位を本編に戻す。
    let keep = if opts.judge.cm_edge_check && ex.ds.ext_opt.flag_no_logo > 0 {
        let segments: Vec<(i64, i64, i32)> = segs
            .iter()
            .map(|r| (r.frm_from as i64, r.frm_to as i64 + 1, r.arstat))
            .collect();
        d.cm_edge_keep_ranges = crate::cm_edges::edge_keep_ranges(
            &segments,
            &d.deep_silences,
            info.fps_num,
            info.fps_den,
        );
        if !d.cm_edge_keep_ranges.is_empty() {
            d.warnings.push("cm_edge_keep_applied");
        }
        crate::program_end::union(&keep, &d.cm_edge_keep_ranges)
    } else {
        keep
    };
    // 不明区間に重なる CM 候補は全体を本編として保護し、自動スキップしない。
    // 判定後の補正より後に行い、映像の欠落に触れる区間は本編に戻す。
    let keep = out::protect_missing_video(keep, &decode.video_gaps, total_frames);
    let json = out::build_json(&d, &keep, &segs);
    let chapter = out::build_chapter(&d, &keep);
    let div = out::build_div(&d);
    let ow = opts.output.overwrite;

    // §9.5: an existing output without --overwrite is a code-2 failure
    // detected before the first write, so nothing is committed
    let file_targets: [(&Option<std::path::PathBuf>, Vec<u8>); 3] = [
        (&opts.output.json, json.clone().into_bytes()),
        (&opts.output.chapter, chapter),
        (&opts.output.div, div),
    ];
    for (path, _) in &file_targets {
        if let Some(p) = path {
            if let Err(msg) = out::check_not_existing(p, ow) {
                eprintln!("ERROR\toutput\t{}", msg);
                return 2;
            }
        }
    }

    // §9.5: files first, stdout last; a cancel stops further commits and the
    // exit code depends on whether any output was already committed
    let mut rc: u8 = 0;
    let mut committed = 0usize;
    let cancel = |committed: usize| -> u8 {
        eprintln!("ERROR\tinterrupt\tinterrupted during output");
        if committed > 0 {
            3
        } else {
            130
        }
    };
    for (path, bytes) in file_targets {
        let Some(p) = path else { continue };
        if interrupted() {
            return cancel(committed);
        }
        match out::write_atomic(p, &bytes, ow, &interrupted) {
            Ok(()) => committed += 1,
            Err(out::WriteError::Interrupted) => return cancel(committed),
            Err(out::WriteError::Failed(msg, code)) => {
                eprintln!("ERROR\toutput\t{}", msg);
                rc = rc.max(code);
            }
        }
    }
    if let Some(fmt) = &opts.output.stdout {
        if interrupted() {
            return cancel(committed);
        }
        let bytes: Vec<u8> = match fmt {
            crate::cli::StdoutFormat::Json => json.into_bytes(),
            crate::cli::StdoutFormat::Chapter => out::build_chapter(&d, &keep),
        };
        match write_stdout(&bytes) {
            Ok(()) => committed += 1,
            // §9.5: the stdout output is cut off; files are already committed
            Err(None) => return cancel(committed),
            Err(Some(e)) => {
                eprintln!("ERROR\toutput\tstdout write failed: {}", e);
                rc = rc.max(3);
            }
        }
    }
    if interrupted() {
        return cancel(committed);
    }
    rc
}

/// §9.5 stdout write that stays cancellable: the signal may be delivered to
/// any thread (decoder threads included), so instead of relying on EINTR the
/// loop waits for POLLOUT in short slices, checks the cancel flag, and writes
/// at most PIPE_BUF bytes, which a pipe reporting POLLOUT accepts without
/// blocking. Err(None) = cancelled; output is cut off at that point.
#[cfg(unix)]
fn write_stdout(bytes: &[u8]) -> Result<(), Option<std::io::Error>> {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    const PIPE_BUF: usize = 4096;
    // fd 1 is owned by the process; ManuallyDrop keeps it open
    let mut out = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(1) });
    let mut off = 0usize;
    while off < bytes.len() {
        if interrupted() {
            return Err(None);
        }
        let mut p = PollFd {
            fd: 1,
            events: POLLOUT,
            revents: 0,
        };
        let r = unsafe { poll(&mut p, 1, 100) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(Some(e));
        }
        if r == 0 {
            continue;
        }
        let end = (off + PIPE_BUF).min(bytes.len());
        match out.write(&bytes[off..end]) {
            Ok(0) => return Err(Some(std::io::ErrorKind::WriteZero.into())),
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Some(e)),
        }
    }
    Ok(())
}

/// §9.5 stdout write on Windows: pipes cannot be polled for writability, so
/// the cancel flag is checked between PIPE_BUF-sized writes only. A write
/// blocked on a reader that stopped draining the pipe is not cancellable.
/// Err(None) = cancelled; output is cut off at that point.
#[cfg(windows)]
fn write_stdout(bytes: &[u8]) -> Result<(), Option<std::io::Error>> {
    use std::io::Write;
    const PIPE_BUF: usize = 4096;
    let mut out = std::io::stdout().lock();
    for chunk in bytes.chunks(PIPE_BUF) {
        if interrupted() {
            return Err(None);
        }
        out.write_all(chunk).map_err(Some)?;
    }
    out.flush().map_err(Some)
}

/// decode result as actually opened by the engine (§4.4 static CPU fallback)
struct DecodeMeta {
    backend: BackendKind,
    gpu_unsupported: bool,
    fallback_reason: Option<String>,
    decode_errors_skipped: u64,
    video_color_changes: u64,
    video_gaps: Vec<(i64, i64)>,
    video_start_us: i64,
}
