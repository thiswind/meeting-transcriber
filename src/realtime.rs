//! 实时增量转写链路（录音中「片段一切出就上传」）：
//! 1. `OnlineSegmenter`：完全因果的在线切段器——滚动阈值（q20-6 dB，每 1 s 用最近 60 s 更新）+ 静音谷（连续 300 ms 取中点）
//!    + 说话人变更候选峰（前后 1.5 s 窗特征差，峰值 >= 阈值且距上次切分 >= 4 s）+ 最大段长（15 s，在回看 3 s 内能量谷底切）。
//!    参数经 2021 年 100 分钟真实录音离线校准；切点两侧各留 0.2 s 重叠，段间最短 2 s。
//! 2. 每切出一段立即编码 16 kHz i16 单声道 WAV，经通道交给后台 worker 线程调用 `scribe_v3`（带术语表 keyterms），
//!    响应落盘 `中间文件/03-转写-分批/批NNN.json`，并把词级时间戳加上整场偏移。
//! 3. 跨批 `speaker_id` 不可直接比较：用 CAM++ 嵌入关联到全局说话人（每批可靠说话人 >= 0.8 s，阈值 0.65）；
//!    < 0.8 s 的短应答不嵌入，归到该批主导说话人并标 pending（待确认）。
//! 4. 增量结果写入 `Arc<Mutex<RealtimeState>>`，由主线程定时器轮询上屏；停止后 `finish()` 汇总全部词级结果，
//!    交 `pipeline::finalize_from_words` 做 DeepSeek 上下文复查与成稿。
use crate::asr::{self, Word};
use crate::config::Config;
use crate::embed::{self, cosine, l2_normalize, Embedder};
use crate::http::ApiError;
use crate::pipeline::Workspace;
use crate::segment::{self, Segment};
use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub const SR: usize = 16_000;
const FRAME: usize = 320; // 20 ms
const DT: f64 = 0.02;
const HALF: usize = 75; // 1.5 s 窗
/// 跨批说话人关联阈值（2021 校准：>=0.8 s 段阈值 0.65 判对 81 判错 0）
pub const CROSS_BATCH_THRESHOLD: f32 = 0.65;
/// 参与嵌入判定的最短说话人时长（秒）
pub const MIN_EMBED_SPEAKER_SECS: f64 = 0.8;
/// 允许新建全局说话人的最短时长（秒）：更短的说话人嵌入不可靠，只挂到已存在的全局标号并标 pending，
/// 避免跨批过分割（2021 录音 300 s 实测：1–2 s 短段各自建标号会把 2 人膨胀成 7 人）。
pub const MIN_NEW_SPEAKER_SECS: f64 = 2.5;

#[derive(Clone, Copy)]
pub struct SegmenterConfig {
    /// 单段上限（秒）
    pub max_seg: f64,
    /// 最短段长（秒）
    pub min_seg: f64,
    /// 说话人变更候选阈值
    pub th_change: f64,
    /// 变更切点的最小间隔（秒）
    pub change_min_gap: f64,
    /// 静音判定连续帧数（20 ms/帧，15 帧 = 300 ms）
    pub sil_run: usize,
    /// 滚动阈值窗口（帧，3000 帧 = 60 s）
    pub win: usize,
    /// 阈值更新间隔（帧，50 帧 = 1 s）
    pub update: usize,
    /// 阈值生效前的最少窗口帧数（200 帧 = 4 s）
    pub warm: usize,
    /// 切点两侧重叠（秒）
    pub overlap_secs: f64,
}

impl Default for SegmenterConfig {
    fn default() -> Self {
        SegmenterConfig {
            max_seg: 15.0,
            min_seg: 2.0,
            th_change: 2.0,
            change_min_gap: 4.0,
            sil_run: 15,
            win: 3000,
            update: 50,
            warm: 200,
            overlap_secs: 0.2,
        }
    }
}

/// 切出的一段待转写音频。
pub struct ReadySegment {
    pub index: usize,
    pub start_sec: f64,
    pub end_sec: f64,
    pub reason: String,
    pub pcm: Vec<f32>,
}

/// 在线切段器（完全因果，只依赖当前帧及之前的特征）。
pub struct OnlineSegmenter {
    cfg: SegmenterConfig,
    overlap: usize,
    frame: usize,
    carry: Vec<f32>,
    // 帧级特征（只增）
    db: Vec<f64>,
    zc: Vec<f64>,
    thr: Vec<f64>,
    cur_thr: f64,
    scores: Vec<f64>,
    // 切分状态
    last: isize,
    sil_start: Option<usize>,
    // PCM 缓冲（只保留上次切点 - 重叠 之后的部分，内存有界）
    pcm: Vec<f32>,
    pcm_start: usize,
    total_samples: usize,
    count: usize,
}

impl OnlineSegmenter {
    pub fn new(cfg: SegmenterConfig) -> Self {
        OnlineSegmenter {
            overlap: (cfg.overlap_secs * SR as f64).round() as usize,
            cfg,
            frame: FRAME,
            carry: Vec::new(),
            db: Vec::new(),
            zc: Vec::new(),
            thr: Vec::new(),
            cur_thr: -45.0,
            scores: Vec::new(),
            last: 0,
            sil_start: None,
            pcm: Vec::new(),
            pcm_start: 0,
            total_samples: 0,
            count: 0,
        }
    }

    pub fn total_secs(&self) -> f64 {
        self.total_samples as f64 / SR as f64
    }

    pub fn frames(&self) -> usize {
        self.db.len()
    }

    /// 追加一段 16 kHz 单声道 f32 PCM，返回本次切出的片段（可能为空）。
    pub fn push(&mut self, samples: &[f32]) -> Vec<ReadySegment> {
        let mut out = Vec::new();
        if samples.is_empty() {
            return out;
        }
        self.pcm.extend_from_slice(samples);
        self.total_samples += samples.len();
        let mut combined = std::mem::take(&mut self.carry);
        combined.extend_from_slice(samples);
        let n_frames = combined.len() / self.frame;
        for k in 0..n_frames {
            let seg = &combined[k * self.frame..(k + 1) * self.frame];
            self.push_frame(seg);
            let n = self.db.len() - 1;
            self.step(n, &mut out);
        }
        self.carry = combined[n_frames * self.frame..].to_vec();
        out
    }

    fn push_frame(&mut self, seg: &[f32]) {
        let rms = (seg.iter().map(|x| x * x).sum::<f32>() / seg.len().max(1) as f32).sqrt();
        self.db.push(20.0 * (rms.max(1e-7)).log10() as f64);
        let zc = seg
            .windows(2)
            .filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0))
            .count() as f64
            / seg.len().max(1) as f64;
        self.zc.push(zc);
    }

    fn step(&mut self, n: usize, out: &mut Vec<ReadySegment>) {
        let cfg = self.cfg;
        // 滚动阈值：每 update 帧用最近 win 帧的 q20 - 6 dB 更新
        if n % cfg.update == 0 {
            let a = n.saturating_sub(cfg.win.saturating_sub(1));
            let w = &self.db[a..=n];
            if w.len() >= cfg.warm {
                let mut s = w.to_vec();
                s.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
                self.cur_thr = s[s.len() / 5] - 6.0;
            }
        }
        self.thr.push(self.cur_thr);
        let thr = self.cur_thr;

        // 规则 1：静音连续 sil_run 帧，取中点切
        if self.db[n] < thr {
            if self.sil_start.is_none() {
                self.sil_start = Some(n);
            }
            if let Some(s) = self.sil_start {
                if n - s + 1 == cfg.sil_run {
                    let c = (s + cfg.sil_run / 2) as isize;
                    if (c - self.last) as f64 * DT >= cfg.min_seg && c > self.last {
                        self.emit(c as usize, "sil", out);
                        self.last = c;
                    }
                }
            }
        } else {
            self.sil_start = None;
        }

        // 规则 2：说话人变更候选峰（局部峰 >= th_change，且距上次切分 >= change_min_gap）
        if n >= HALF {
            let j = n - HALF;
            let sc = if j >= HALF {
                let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
                let b0 = mean(&self.db[j - HALF..j]);
                let a0 = mean(&self.db[j..j + HALF]);
                let b1 = mean(&self.zc[j - HALF..j]);
                let a1 = mean(&self.zc[j..j + HALF]);
                ((a0 - b0) / 8.0).abs() + (a1 - b1).abs() * 4.0
            } else {
                -1e9
            };
            self.scores.push(sc);
            if sc > -1e8 && j >= 2 {
                let c = j - 1;
                if scores_at(&self.scores, c) >= cfg.th_change
                    && scores_at(&self.scores, c) > scores_at(&self.scores, c - 1)
                    && scores_at(&self.scores, c) >= scores_at(&self.scores, c + 1)
                    && (c as isize - self.last) as f64 * DT >= cfg.change_min_gap
                {
                    self.emit(c, "chg", out);
                    self.last = c as isize;
                }
            }
        }

        // 规则 3：最大段长，在回看 3 s 内 3 帧平滑能量最小处切（距上次切 < min_seg 则切当前帧）
        if (n as isize - self.last) as f64 * DT >= cfg.max_seg {
            let a = self.last.max(n as isize - 150).max(0) as usize;
            let m = n.saturating_sub(a);
            let mut idx = n;
            if m > 0 {
                let mut best = 0usize;
                let mut best_v = f64::MAX;
                for i in 0..m {
                    let mut v = self.db[a + i];
                    if i > 0 {
                        v += self.db[a + i - 1];
                    }
                    if i + 1 < m {
                        v += self.db[a + i + 1];
                    }
                    if v < best_v {
                        best_v = v;
                        best = i;
                    }
                }
                let cand = a + best;
                if (cand as isize - self.last) as f64 * DT >= cfg.min_seg {
                    idx = cand;
                }
            }
            self.emit(idx, "max", out);
            self.last = idx as isize;
        }
    }

    fn slice_pcm(&self, start_sample: usize, end_sample: usize, out: &mut Vec<ReadySegment>) -> f64 {
        let buf_start = self.pcm_start;
        let s0 = start_sample.max(buf_start).saturating_sub(buf_start);
        let e0 = end_sample.saturating_sub(buf_start).min(self.pcm.len());
        let pcm = if e0 > s0 {
            self.pcm[s0..e0].to_vec()
        } else {
            Vec::new()
        };
        let real_start = (buf_start + s0.min(self.pcm.len())) as f64 / SR as f64;
        let end_sec = real_start + pcm.len() as f64 / SR as f64;
        out.push(ReadySegment {
            index: self.count,
            start_sec: real_start,
            end_sec,
            reason: String::new(),
            pcm,
        });
        real_start
    }

    fn emit(&mut self, c_frame: usize, reason: &str, out: &mut Vec<ReadySegment>) {
        let c_sample = c_frame * self.frame;
        let prev = self.last.max(0) as usize * self.frame;
        let start = prev.saturating_sub(self.overlap);
        let end = (c_sample + self.overlap).min(self.total_samples);
        self.count += 1;
        let before = out.len();
        self.slice_pcm(start, end, out);
        if out.len() > before {
            out[before].reason = reason.to_string();
        }
        // 释放已切出的 PCM，只保留下次切点前 0.2 s
        let keep_from = c_sample.saturating_sub(self.overlap).max(self.pcm_start);
        let drop_n = keep_from - self.pcm_start;
        if drop_n > 0 && drop_n <= self.pcm.len() {
            self.pcm.drain(..drop_n);
            self.pcm_start += drop_n;
        }
    }

    /// 录音结束：把剩余尾部（不足 0.3 s 丢弃）切出。
    pub fn flush(&mut self) -> Option<ReadySegment> {
        let prev = self.last.max(0) as usize * self.frame;
        let start = prev.saturating_sub(self.overlap);
        let end = self.total_samples;
        if end.saturating_sub(start) < (SR as f64 * 0.3) as usize {
            return None;
        }
        let mut out = Vec::new();
        self.count += 1;
        let before = out.len();
        self.slice_pcm(start, end, &mut out);
        if out.len() > before {
            out[before].reason = "tail".to_string();
        }
        let seg = out.pop()?;
        self.pcm.clear();
        self.pcm_start = end;
        Some(seg)
    }

    /// 整场静音区（按各帧当时的滚动阈值判定，连续 >= 300 ms）。
    pub fn silence_report(&self) -> segment::SilenceReport {
        let mut regions = Vec::new();
        let mut run_start: Option<usize> = None;
        for i in 0..self.db.len() {
            let is_sil = self.db[i] < self.thr.get(i).copied().unwrap_or(-45.0);
            if is_sil {
                if run_start.is_none() {
                    run_start = Some(i);
                }
            } else if let Some(s) = run_start.take() {
                if i - s >= 15 {
                    let start = s as f64 * DT;
                    let end = i as f64 * DT;
                    regions.push(segment::SilenceRegion {
                        start,
                        end,
                        mid: (start + end) / 2.0,
                    });
                }
            }
        }
        if let Some(s) = run_start {
            if self.db.len() - s >= 15 {
                let start = s as f64 * DT;
                let end = self.db.len() as f64 * DT;
                regions.push(segment::SilenceRegion {
                    start,
                    end,
                    mid: (start + end) / 2.0,
                });
            }
        }
        let threshold = {
            let mut sorted = self.db.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            if sorted.is_empty() {
                -60.0
            } else {
                sorted[sorted.len() / 5] - 6.0
            }
        };
        segment::SilenceReport {
            frame_ms: 20,
            silence_threshold_db: threshold,
            regions,
        }
    }

    /// 整场说话人变更候选（与 AcousticTracker::change_candidates 同算法）。
    pub fn change_candidates(&self) -> Vec<segment::ChangeCandidate> {
        let mut scores = vec![0.0f64; self.db.len()];
        if self.db.len() < HALF * 2 + 2 {
            return vec![];
        }
        for i in HALF..self.db.len() - HALF {
            let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
            let b0 = mean(&self.db[i - HALF..i]);
            let a0 = mean(&self.db[i..i + HALF]);
            let b1 = mean(&self.zc[i - HALF..i]);
            let a1 = mean(&self.zc[i..i + HALF]);
            scores[i] = ((a0 - b0) / 8.0).abs() + (a1 - b1).abs() * 4.0;
        }
        let mut peaks = Vec::new();
        for i in HALF + 1..self.db.len().saturating_sub(HALF + 1) {
            if scores[i] >= 0.8 && scores[i] > scores[i - 1] && scores[i] >= scores[i + 1] {
                peaks.push(segment::ChangeCandidate {
                    time: i as f64 * DT,
                    score: scores[i],
                });
            }
        }
        peaks
    }
}

fn scores_at(scores: &[f64], i: usize) -> f64 {
    scores.get(i).copied().unwrap_or(-1e9)
}

/// 16 kHz 单声道 f32 PCM → WAV 字节（16 bit 整数）。
pub fn encode_wav_16k(pcm: &[f32]) -> Result<Vec<u8>, String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SR as u32,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::with_capacity(pcm.len() * 2 + 44));
    {
        let mut w = hound::WavWriter::new(&mut cursor, spec).map_err(|e| format!("WAV 初始化失败: {e}"))?;
        for &s in pcm {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            w.write_sample(v).map_err(|e| format!("WAV 写入失败: {e}"))?;
        }
        w.finalize().map_err(|e| format!("WAV 收尾失败: {e}"))?;
    }
    Ok(cursor.into_inner())
}

#[derive(Clone, Debug)]
pub struct LiveSegment {
    pub batch: usize,
    pub start: f64,
    pub end: f64,
    pub raw_speaker: String,
    pub speaker: String,
    pub text: String,
    pub is_reply: bool,
    pub pending: bool,
}

/// 供界面轮询的实时状态。
#[derive(Default, Clone)]
pub struct RealtimeState {
    /// 已切出的批次数
    pub batches_cut: usize,
    /// 已上传并返回的批次数
    pub batches_done: usize,
    /// 增量发言流（按批次到达顺序）
    pub segments: Vec<LiveSegment>,
    /// 上传失败的批次数（等待重试）
    pub failed_batches: usize,
    pub last_error: Option<String>,
    /// 错误类别：auth / quota / rate / other
    pub error_kind: Option<String>,
    /// 因鉴权/额度错误暂停上传
    pub paused: bool,
    /// 录音中人工设定的说话人显示名（全局标号 → 名称）；停止后写入词级结果供终稿使用
    pub speaker_names: BTreeMap<String, String>,
}

struct SegmentJob {
    index: usize,
    start_sec: f64,
    end_sec: f64,
    reason: String,
    pcm: Vec<f32>,
}

enum WorkerMsg {
    Job(SegmentJob),
    Retry,
    Shutdown(Sender<FinishReport>),
}

/// 停止录音后的汇总结果。
#[derive(Default, Clone)]
pub struct FinishReport {
    pub words: Vec<Word>,
    pub failed: usize,
    pub error: Option<String>,
    pub error_kind: Option<String>,
    pub duration_secs: f64,
}

struct Mapping {
    local: String,
    global: String,
    similarity: Option<f32>,
    method: String,
}

/// 全局说话人库：全局 id（speaker_N）→ 嵌入和与计数，质心为归一化均值。
struct GlobalSpeakers {
    next_id: usize,
    entries: Vec<(String, Vec<f32>, usize)>,
}

impl GlobalSpeakers {
    fn new() -> Self {
        GlobalSpeakers {
            next_id: 0,
            entries: Vec::new(),
        }
    }

    fn best_match(&self, emb: &[f32]) -> Option<(String, f32)> {
        let mut best: Option<(String, f32)> = None;
        for (id, sum, _) in &self.entries {
            let c = l2_normalize(sum.clone());
            let sim = cosine(emb, &c);
            if sim >= CROSS_BATCH_THRESHOLD && best.as_ref().map(|(_, b)| sim > *b).unwrap_or(true) {
                best = Some((id.clone(), sim));
            }
        }
        best
    }

    /// 最近似的全局说话人（不设阈值；用于给不可靠短段做软归属并标 pending）
    fn best_similar(&self, emb: &[f32]) -> Option<(String, f32)> {
        let mut best: Option<(String, f32)> = None;
        for (id, sum, count) in &self.entries {
            if *count == 0 {
                continue;
            }
            let c = l2_normalize(sum.clone());
            let sim = cosine(emb, &c);
            if best.as_ref().map(|(_, b)| sim > *b).unwrap_or(true) {
                best = Some((id.clone(), sim));
            }
        }
        best
    }

    /// 全局库里最近登记且带嵌入的标号（用于无嵌入短段的兜底归属）
    fn latest_with_embedding(&self) -> Option<String> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.2 > 0)
            .map(|e| e.0.clone())
    }

    /// 取占位编号（无嵌入），没有则新建；供无法嵌入的短段先占位
    fn placeholder_id(&mut self) -> String {
        if let Some((id, _, _)) = self.entries.iter().find(|e| e.2 == 0) {
            return id.clone();
        }
        self.register_new(None)
    }

    /// 首个带嵌入的新说话人：若库里只有占位（无嵌入）条目，则并入该占位，避免占位与新建重复
    fn register_or_fill(&mut self, emb: &[f32]) -> String {
        if let Some(e) = self.entries.iter_mut().find(|e| e.2 == 0) {
            e.1 = emb.to_vec();
            e.2 = 1;
            return e.0.clone();
        }
        self.register_new(Some(emb))
    }

    fn register_new(&mut self, emb: Option<&[f32]>) -> String {
        let id = format!("speaker_{}", self.next_id);
        self.next_id += 1;
        self.entries.push((id.clone(), emb.map(|e| e.to_vec()).unwrap_or_else(|| vec![0.0; 192]), if emb.is_some() { 1 } else { 0 }));
        id
    }

    fn add_embedding(&mut self, id: &str, emb: &[f32]) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.0 == id) {
            if e.2 == 0 && e.1.len() == emb.len() {
                e.1 = emb.to_vec();
            } else if e.1.len() == emb.len() {
                for (a, b) in e.1.iter_mut().zip(emb) {
                    *a += *b;
                }
            }
            e.2 += 1;
        }
    }
}

struct Worker {
    cfg: Config,
    ws: Workspace,
    keyterms: Vec<String>,
    state: Arc<Mutex<RealtimeState>>,
    embedder: Option<Embedder>,
    embedder_tried: bool,
    speakers: GlobalSpeakers,
    all_words: Vec<Word>,
    failed: Vec<SegmentJob>,
    paused: bool,
    duration: f64,
}

impl Worker {
    fn set_error(&mut self, kind: &str, msg: String) {
        if let Ok(mut st) = self.state.lock() {
            st.last_error = Some(msg);
            st.error_kind = Some(kind.to_string());
            st.paused = self.paused;
        }
    }

    fn sync_failed(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.failed_batches = self.failed.len();
            st.paused = self.paused;
        }
    }

    fn ensure_embedder(&mut self) -> Option<&mut Embedder> {
        if !self.embedder_tried {
            self.embedder_tried = true;
            if let Some(model) = embed::find_model() {
                self.embedder = Embedder::new(&model).ok();
            }
        }
        self.embedder.as_mut()
    }

    fn handle_job(&mut self, job: SegmentJob) {
        if self.paused {
            self.failed.push(job);
            self.sync_failed();
            return;
        }
        let wav = match encode_wav_16k(&job.pcm) {
            Ok(w) => w,
            Err(e) => {
                self.set_error("other", e);
                self.failed.push(job);
                self.sync_failed();
                return;
            }
        };
        match asr::transcribe_bytes(&self.cfg, &wav, "audio.wav", &self.keyterms, &mut |_| {}) {
            Ok(resp) => {
                if let Ok(mut st) = self.state.lock() {
                    st.last_error = None;
                    st.error_kind = None;
                }
                let idx = job.index;
                self.handle_response(job, resp);
                self.failed.retain(|j| j.index != idx);
                self.sync_failed();
            }
            Err(e) => {
                let (kind, text) = classify(&e);
                if kind == "auth" || kind == "quota" || kind == "rate" {
                    self.paused = true;
                }
                self.set_error(kind, format!("第 {} 批：{}", job.index, text));
                self.failed.push(job);
                self.sync_failed();
            }
        }
    }

    fn handle_response(&mut self, job: SegmentJob, resp: crate::asr::TranscriptResponse) {
        let words = resp.words.clone();
        // ---- 每批局部说话人统计（时长与嵌入）----
        let mut by_local: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        for (i, w) in words.iter().enumerate() {
            if w.kind.as_deref().unwrap_or("word") != "word" || w.text.trim().is_empty() {
                continue;
            }
            let sp = w.speaker_id.clone().unwrap_or_else(|| "speaker_0".into());
            if !by_local.contains_key(&sp) {
                order.push(sp.clone());
            }
            by_local.entry(sp).or_default().push(i);
        }
        // 整批只有背景音/音效事件、没有真实词时不做说话人映射，也不注册新说话人
        if order.is_empty() {
            let dir = self.ws.inter_dir().join("03-转写-分批");
            let _ = std::fs::create_dir_all(&dir);
            let payload = serde_json::json!({
                "batch": job.index,
                "offset_secs": job.start_sec,
                "end_secs": job.end_sec,
                "reason": job.reason,
                "mapping": [],
                "response": resp,
            });
            if let Ok(text) = serde_json::to_string_pretty(&payload) {
                let _ = std::fs::write(dir.join(format!("批{:03}.json", job.index)), text);
            }
            if let Ok(mut st) = self.state.lock() {
                st.batches_done += 1;
            }
            return;
        }
        let dur_of = |idxs: &[usize]| -> f64 {
            idxs.iter().map(|&i| (words[i].end - words[i].start).max(0.0)).sum()
        };
        let mut durs: BTreeMap<String, f64> = BTreeMap::new();
        for (sp, idxs) in &by_local {
            durs.insert(sp.clone(), dur_of(idxs));
        }
        // 主导说话人（时长最大者）
        let dominant = order
            .iter()
            .max_by(|a, b| durs[*a].partial_cmp(&durs[*b]).unwrap_or(std::cmp::Ordering::Equal))
            .cloned()
            .unwrap_or_else(|| "speaker_0".into());

        let mut mapping: Vec<Mapping> = Vec::new();
        let mut mapped: BTreeMap<String, (String, bool)> = BTreeMap::new(); // local -> (global, short)

        // 1) 可靠说话人（>= 0.8 s）计算嵌入并匹配
        let mut local_embs: Vec<(String, Vec<f32>)> = Vec::new();
        for sp in &order {
            let dur = durs.get(sp).copied().unwrap_or(0.0);
            if dur < MIN_EMBED_SPEAKER_SECS {
                continue;
            }
            let Some(idxs) = by_local.get(sp) else { continue };
            let mut seg_pcm: Vec<f32> = Vec::new();
            for &i in idxs {
                let s = (words[i].start * SR as f64).round() as isize;
                let e = (words[i].end * SR as f64).round() as isize;
                let s = s.max(0) as usize;
                let e = e.max(0).min(job.pcm.len() as isize) as usize;
                if e > s {
                    seg_pcm.extend_from_slice(&job.pcm[s..e]);
                }
            }
            let emb = if seg_pcm.len() as f64 / SR as f64 >= MIN_EMBED_SPEAKER_SECS {
                match self.ensure_embedder() {
                    Some(em) => em.embed(&seg_pcm).ok(),
                    None => None,
                }
            } else {
                None
            };
            if let Some(v) = emb {
                local_embs.push((sp.clone(), v));
            }
        }
        for (sp, emb) in &local_embs {
            let dur = durs.get(sp).copied().unwrap_or(0.0);
            if let Some((gid, sim)) = self.speakers.best_match(emb) {
                self.speakers.add_embedding(&gid, emb);
                mapped.insert(sp.clone(), (gid.clone(), false));
                mapping.push(Mapping {
                    local: sp.clone(),
                    global: gid,
                    similarity: Some(sim),
                    method: "embedding".into(),
                });
            } else if dur >= MIN_NEW_SPEAKER_SECS {
                let gid = self.speakers.register_or_fill(emb);
                mapped.insert(sp.clone(), (gid.clone(), false));
                mapping.push(Mapping {
                    local: sp.clone(),
                    global: gid,
                    similarity: None,
                    method: "new".into(),
                });
            } else if let Some((gid, sim)) = self.speakers.best_similar(emb) {
                // 1.2–2.5 s 的说话人嵌入可靠性不足（判错风险高），不新建全局标号：
                // 挂到最近的已有全局标号，标 pending 待事后 DeepSeek/人工确认；短段嵌入也不并入质心
                mapped.insert(sp.clone(), (gid.clone(), true));
                mapping.push(Mapping {
                    local: sp.clone(),
                    global: gid,
                    similarity: Some(sim),
                    method: "short_nearest".into(),
                });
            } else {
                let gid = self.speakers.placeholder_id();
                mapped.insert(sp.clone(), (gid.clone(), true));
                mapping.push(Mapping {
                    local: sp.clone(),
                    global: gid,
                    similarity: None,
                    method: "short_placeholder".into(),
                });
            }
        }
        // 2) 主导说话人若仍未映射（整批只有 < 0.8 s 的极短词，没有嵌入）：
        //    不新建全局标号，挂到最近登记的全局说话人并标 pending，避免 ghost 标号
        let fallback = self
            .speakers
            .latest_with_embedding()
            .unwrap_or_else(|| self.speakers.placeholder_id());
        if !mapped.contains_key(&dominant) {
            mapped.insert(dominant.clone(), (fallback.clone(), true));
            mapping.push(Mapping {
                local: dominant.clone(),
                global: fallback.clone(),
                similarity: None,
                method: "short_attached".into(),
            });
        }
        // 3) 其余短说话人（< 0.8 s）归到该批主导说话人的全局标号并标 pending
        let dom_global = mapped
            .get(&dominant)
            .map(|(g, _)| g.clone())
            .unwrap_or(fallback);
        for sp in &order {
            if mapped.contains_key(sp) {
                continue;
            }
            mapped.insert(sp.clone(), (dom_global.clone(), true));
            mapping.push(Mapping {
                local: sp.clone(),
                global: dom_global.clone(),
                similarity: None,
                method: "short_attached".into(),
            });
        }

        // ---- 增量展示发言段：先在局部标号上切段，再映射到全局标号 ----
        let mut segs: Vec<Segment> = segment::build_first_pass_segments(&words);
        let mut live: Vec<LiveSegment> = Vec::new();
        for seg in segs.iter_mut() {
            let (gid, short) = mapped
                .get(&seg.raw_speaker)
                .cloned()
                .unwrap_or((seg.raw_speaker.clone(), false));
            seg.raw_speaker = gid.clone();
            seg.speaker = segment::pretty_speaker(&gid);
            if short {
                seg.pending = true;
            }
            live.push(LiveSegment {
                batch: job.index,
                start: seg.start + job.start_sec,
                end: seg.end + job.start_sec,
                raw_speaker: gid,
                speaker: seg.speaker.clone(),
                text: seg.text.clone(),
                is_reply: seg.is_reply,
                pending: seg.pending,
            });
        }

        // ---- 写入整场词级结果（绝对时间 + 全局标号）----
        let mut global_words: Vec<Word> = Vec::with_capacity(words.len());
        for w in &words {
            let mut w2 = w.clone();
            w2.start += job.start_sec;
            w2.end += job.start_sec;
            if let Some(sp) = &w.speaker_id {
                if let Some((gid, _)) = mapped.get(sp) {
                    w2.speaker_id = Some(gid.clone());
                }
            }
            global_words.push(w2);
        }
        self.all_words.extend(global_words);

        // ---- 分批原始响应落盘 ----
        let dir = self.ws.inter_dir().join("03-转写-分批");
        let _ = std::fs::create_dir_all(&dir);
        let payload = serde_json::json!({
            "batch": job.index,
            "offset_secs": job.start_sec,
            "end_secs": job.end_sec,
            "reason": job.reason,
            "mapping": mapping.iter().map(|m| serde_json::json!({
                "local": m.local, "global": m.global, "similarity": m.similarity, "method": m.method
            })).collect::<Vec<_>>(),
            "response": resp,
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            let _ = std::fs::write(dir.join(format!("批{:03}.json", job.index)), text);
        }

        if let Ok(mut st) = self.state.lock() {
            st.segments.extend(live);
            st.batches_done += 1;
        }
    }

    fn write_merged(&self) {
        let words = merge_dedupe(&self.all_words);
        let payload = serde_json::json!({
            "batches": self.state.lock().map(|s| s.batches_done).unwrap_or(0),
            "words": words,
            "source": "03-转写-分批/*.json",
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            let _ = std::fs::write(self.ws.inter_dir().join("04-转写-合并.json"), text);
        }
    }
}

fn classify(e: &ApiError) -> (&'static str, String) {
    let kind = match e {
        ApiError::Auth(_) => "auth",
        ApiError::Quota(_) => "quota",
        ApiError::RateLimited(_) => "rate",
        _ => "other",
    };
    (kind, format!("{e}（{}）", e.user_hint()))
}

/// 实时转写会话：录音期间 `push` 喂 PCM，停止后 `finish` 取回全部词级结果。
pub struct RealtimeSession {
    cfg: Config,
    ws: Workspace,
    state: Arc<Mutex<RealtimeState>>,
    segmenter: Arc<Mutex<OnlineSegmenter>>,
    tx: Option<Sender<WorkerMsg>>,
    join: Option<JoinHandle<()>>,
}

impl RealtimeSession {
    pub fn start(cfg: Config, ws: Workspace, keyterms: Vec<String>, seg_cfg: SegmenterConfig) -> Self {
        let state = Arc::new(Mutex::new(RealtimeState::default()));
        let segmenter = Arc::new(Mutex::new(OnlineSegmenter::new(seg_cfg)));
        let (tx, rx): (Sender<WorkerMsg>, Receiver<WorkerMsg>) = channel();
        let mut worker = Worker {
            cfg: cfg.clone(),
            ws: ws.clone(),
            keyterms,
            state: state.clone(),
            embedder: None,
            embedder_tried: false,
            speakers: GlobalSpeakers::new(),
            all_words: Vec::new(),
            failed: Vec::new(),
            paused: false,
            duration: 0.0,
        };
        let join = std::thread::Builder::new()
            .name("realtime-asr-worker".into())
            .spawn(move || {
                for msg in rx {
                    match msg {
                        WorkerMsg::Job(job) => worker.handle_job(job),
                        WorkerMsg::Retry => {
                            worker.paused = false;
                            let jobs = std::mem::take(&mut worker.failed);
                            worker.sync_failed();
                            for job in jobs {
                                if worker.paused {
                                    worker.failed.push(job);
                                } else {
                                    worker.handle_job(job);
                                }
                            }
                            worker.sync_failed();
                        }
                        WorkerMsg::Shutdown(reply) => {
                            worker.write_merged();
                            let mut words = merge_dedupe(&worker.all_words);
                            // 录音中人工改过的说话人显示名：把词级结果的 speaker_id 从全局标号换成名称，
                            // 下游终稿（05/07 语音段、DeepSeek 复查、Markdown）即按该名称生成。
                            let names = worker
                                .state
                                .lock()
                                .map(|s| s.speaker_names.clone())
                                .unwrap_or_default();
                            if !names.is_empty() {
                                for w in &mut words {
                                    if let Some(sp) = &w.speaker_id {
                                        if let Some(name) = names.get(sp) {
                                            w.speaker_id = Some(name.clone());
                                        }
                                    }
                                }
                            }
                            let (error, error_kind) = worker
                                .state
                                .lock()
                                .map(|s| (s.last_error.clone(), s.error_kind.clone()))
                                .unwrap_or((None, None));
                            let _ = reply.send(FinishReport {
                                words,
                                failed: worker.failed.len(),
                                error,
                                error_kind,
                                duration_secs: worker.duration,
                            });
                        }
                    }
                }
            })
            .expect("spawn realtime-asr-worker");
        RealtimeSession {
            cfg,
            ws,
            state,
            segmenter,
            tx: Some(tx),
            join: Some(join),
        }
    }

    pub fn state(&self) -> Arc<Mutex<RealtimeState>> {
        self.state.clone()
    }

    /// 喂入一段 16 kHz 单声道 f32 PCM（在音频采集回调线程调用；切出的片段立即送后台上传）。
    pub fn push(&self, samples: &[f32]) {
        let segs = match self.segmenter.lock() {
            Ok(mut s) => s.push(samples),
            Err(_) => return,
        };
        if segs.is_empty() {
            return;
        }
        if let Ok(mut st) = self.state.lock() {
            st.batches_cut += segs.len();
        }
        if let Some(tx) = &self.tx {
            for s in segs {
                let _ = tx.send(WorkerMsg::Job(SegmentJob {
                    index: s.index,
                    start_sec: s.start_sec,
                    end_sec: s.end_sec,
                    reason: s.reason,
                    pcm: s.pcm,
                }));
            }
        }
    }

    pub fn duration_secs(&self) -> f64 {
        self.segmenter.lock().map(|s| s.total_secs()).unwrap_or(0.0)
    }

    /// 停止录音：切出尾部片段、写出静音边界/变更候选、等待全部批次返回。
    pub fn finish(&mut self) -> FinishReport {
        let (tail, duration, silence, changes) = {
            let mut s = match self.segmenter.lock() {
                Ok(s) => s,
                Err(_) => return FinishReport::default(),
            };
            let tail = s.flush();
            let duration = s.total_secs();
            (tail, duration, s.silence_report(), s.change_candidates())
        };
        write_json(&self.ws.inter_dir().join("01-静音边界.json"), &silence);
        write_json(&self.ws.inter_dir().join("02-说话人变更候选.json"), &changes);
        if let Some(t) = tail {
            if let Ok(mut st) = self.state.lock() {
                st.batches_cut += 1;
            }
            if let Some(tx) = &self.tx {
                let _ = tx.send(WorkerMsg::Job(SegmentJob {
                    index: t.index,
                    start_sec: t.start_sec,
                    end_sec: t.end_sec,
                    reason: t.reason,
                    pcm: t.pcm,
                }));
            }
        }
        self.wait_shutdown(duration)
    }

    /// 重试失败批次（鉴权/额度错误修复后调用），返回新的汇总结果。
    pub fn retry_failed(&mut self) -> FinishReport {
        let duration = self.duration_secs();
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerMsg::Retry);
        }
        self.wait_shutdown(duration)
    }

    fn wait_shutdown(&mut self, duration: f64) -> FinishReport {
        let (rtx, rrx) = channel();
        if let Some(tx) = &self.tx {
            if tx.send(WorkerMsg::Shutdown(rtx)).is_err() {
                return FinishReport {
                    duration_secs: duration,
                    ..Default::default()
                };
            }
        }
        match rrx.recv() {
            Ok(mut r) => {
                r.duration_secs = duration;
                r
            }
            Err(_) => FinishReport {
                duration_secs: duration,
                ..Default::default()
            },
        }
    }

    pub fn workspace(&self) -> &Workspace {
        &self.ws
    }

    pub fn cfg(&self) -> &Config {
        &self.cfg
    }
}

impl Drop for RealtimeSession {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// 合并各批词级结果：按开始时间排序，并去掉切点两侧 0.2 s 重叠区里两批重复识别的词。
fn merge_dedupe(all: &[Word]) -> Vec<Word> {
    let mut words: Vec<Word> = all.to_vec();
    words.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.end.partial_cmp(&b.end).unwrap_or(std::cmp::Ordering::Equal))
    });
    let is_tok = |w: &Word| w.kind.as_deref().unwrap_or("word") == "word" && !w.text.trim().is_empty();
    let mut out: Vec<Word> = Vec::with_capacity(words.len());
    let mut kept_tokens: Vec<(f64, f64, String)> = Vec::new();
    for w in words {
        if is_tok(&w) {
            let t = w.text.trim().to_string();
            let dur = (w.end - w.start).max(1e-6);
            let dup = kept_tokens.iter().any(|(ks, ke, kt)| {
                *kt == t && (ke.min(w.end) - ks.max(w.start)).max(0.0) > dur * 0.5
            });
            if dup {
                continue;
            }
            kept_tokens.push((w.start, w.end, t));
        }
        out.push(w);
    }
    out
}

fn write_json<T: serde::Serialize>(path: &std::path::Path, value: &T) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(value) {
        let _ = std::fs::write(path, text);
    }
}
