//! 声学层（本机纯信号处理，无模型）：
//! 静音检测（20 ms 帧能量）、说话人变更候选（帧特征滑窗），以及 scribe_v3 词级结果 → 首轮语音段。
use crate::asr::Word;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SilenceRegion {
    pub start: f64,
    pub end: f64,
    pub mid: f64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SilenceReport {
    pub frame_ms: u32,
    pub silence_threshold_db: f64,
    pub regions: Vec<SilenceRegion>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChangeCandidate {
    pub time: f64,
    pub score: f64,
}

/// 流式声学特征收集器：只保留每 20 ms 帧的 (能量 dB, 零交叉率)，不保留 PCM。
pub struct AcousticTracker {
    frame: usize,
    carry: Vec<f32>,
    pub db: Vec<f64>,
    pub zc: Vec<f64>,
}

impl AcousticTracker {
    pub fn new(sample_rate: usize) -> Self {
        let frame = (sample_rate / 50).max(1); // 20 ms
        AcousticTracker {
            frame,
            carry: Vec::new(),
            db: Vec::new(),
            zc: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[f32]) {
        let mut buf: Vec<f32>;
        let data: &[f32] = if self.carry.is_empty() {
            chunk
        } else {
            buf = std::mem::take(&mut self.carry);
            buf.extend_from_slice(chunk);
            // 先把完整帧算掉
            let n = buf.len() / self.frame;
            for i in 0..n {
                self.frame_stats(&buf[i * self.frame..(i + 1) * self.frame]);
            }
            let rest = buf[n * self.frame..].to_vec();
            self.carry = rest;
            return;
        };
        let n = data.len() / self.frame;
        for i in 0..n {
            self.frame_stats(&data[i * self.frame..(i + 1) * self.frame]);
        }
        self.carry = data[n * self.frame..].to_vec();
    }

    fn frame_stats(&mut self, seg: &[f32]) {
        let rms = (seg.iter().map(|x| x * x).sum::<f32>() / seg.len().max(1) as f32).sqrt();
        self.db.push(20.0 * (rms.max(1e-7)).log10() as f64);
        let zc = seg
            .windows(2)
            .filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0))
            .count() as f64
            / seg.len().max(1) as f64;
        self.zc.push(zc);
    }

    /// 静音区：RMS 低于 20% 分位再降 6 dB，且持续 >= 300 ms。
    pub fn silence_report(&self) -> SilenceReport {
        if self.db.is_empty() {
            return SilenceReport {
                frame_ms: 20,
                silence_threshold_db: -60.0,
                regions: vec![],
            };
        }
        let mut sorted = self.db.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let q20 = sorted[sorted.len() / 5];
        let threshold = q20 - 6.0;
        let mut regions = Vec::new();
        let mut run_start: Option<usize> = None;
        for (i, &v) in self.db.iter().enumerate() {
            if v < threshold {
                if run_start.is_none() {
                    run_start = Some(i);
                }
            } else if let Some(s) = run_start.take() {
                if i - s >= 15 {
                    let start = s as f64 * 0.02;
                    let end = i as f64 * 0.02;
                    regions.push(SilenceRegion {
                        start,
                        end,
                        mid: (start + end) / 2.0,
                    });
                }
            }
        }
        if let Some(s) = run_start {
            if self.db.len() - s >= 15 {
                let start = s as f64 * 0.02;
                let end = self.db.len() as f64 * 0.02;
                regions.push(SilenceRegion {
                    start,
                    end,
                    mid: (start + end) / 2.0,
                });
            }
        }
        SilenceReport {
            frame_ms: 20,
            silence_threshold_db: threshold,
            regions,
        }
    }

    /// 说话人变更候选：前后各 1.5 s 窗口的能量与零交叉率均值差超过阈值处取局部峰。
    pub fn change_candidates(&self) -> Vec<ChangeCandidate> {
        let half = 75usize; // 1.5 s / 20 ms
        if self.db.len() < half * 2 + 2 {
            return vec![];
        }
        let mut scores = vec![0.0f64; self.db.len()];
        for i in half..self.db.len() - half {
            let mean = |v: &[f64]| -> f64 { v.iter().sum::<f64>() / v.len() as f64 };
            let b0 = mean(&self.db[i - half..i]);
            let a0 = mean(&self.db[i..i + half]);
            let b1 = mean(&self.zc[i - half..i]);
            let a1 = mean(&self.zc[i..i + half]);
            scores[i] = ((a0 - b0) / 8.0).abs() + (a1 - b1).abs() * 4.0;
        }
        let mut peaks = Vec::new();
        for i in half + 1..self.db.len().saturating_sub(half + 1) {
            if scores[i] >= 0.8 && scores[i] > scores[i - 1] && scores[i] >= scores[i + 1] {
                peaks.push(ChangeCandidate {
                    time: i as f64 * 0.02,
                    score: scores[i],
                });
            }
        }
        peaks
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct WordTime {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Segment {
    /// 终稿序号（1 起）
    pub index: usize,
    pub text: String,
    pub start: f64,
    pub end: f64,
    /// 展示名（说话人 A / 或命名后的人名）
    pub speaker: String,
    /// 原始 scribe_v3 标号（形如 speaker_0）
    pub raw_speaker: String,
    /// 是否短应答（≤1.0 s 且为应答词）
    pub is_reply: bool,
    /// 归属不确定，待用户确认
    pub pending: bool,
    #[serde(default)]
    pub word_times: Vec<WordTime>,
}

pub fn is_reply_text(t: &str) -> bool {
    let t = t.trim().trim_matches(|c: char| !c.is_alphanumeric());
    matches!(
        t,
        "嗯" | "对"
            | "好"
            | "行"
            | "是"
            | "是的"
            | "好吧"
            | "对的"
            | "嗯嗯"
            | "对对"
            | "好嘞"
            | "可以"
            | "没问题"
            | "ok"
            | "OK"
            | "嗯好"
            | "好好"
    )
}

pub fn join_words(g: &[&Word]) -> String {
    let mut text = String::new();
    for w in g {
        let piece = w.text.as_str();
        if text.is_empty() {
            text.push_str(piece);
            continue;
        }
        let prev = text.chars().last().unwrap_or(' ');
        let cur = piece.chars().next().unwrap_or(' ');
        let need_space = prev.is_ascii_alphanumeric() && cur.is_ascii_alphanumeric();
        if need_space && !text.ends_with(' ') {
            text.push(' ');
        }
        text.push_str(piece);
    }
    text
}

/// 把 scribe_v3 的词级结果按说话人标号切分为首轮语音段。
/// 说话人变更点优先：标号切换必切；其次静音（间隔 > 1.6 s 切）；同段超 30 s 在中点再切。
pub fn build_first_pass_segments(words: &[Word]) -> Vec<Segment> {
    let toks: Vec<&Word> = words
        .iter()
        .filter(|w| w.kind.as_deref().unwrap_or("word") == "word" && !w.text.trim().is_empty())
        .collect();
    if toks.is_empty() {
        return vec![];
    }
    let mut groups: Vec<Vec<&Word>> = Vec::new();
    let mut cur: Vec<&Word> = Vec::new();
    for w in toks {
        let sp = w.speaker_id.clone().unwrap_or_else(|| "speaker_0".into());
        let new_group = if let Some(last) = cur.last() {
            let last_sp = last
                .speaker_id
                .clone()
                .unwrap_or_else(|| "speaker_0".into());
            sp != last_sp || (w.start - last.end) > 1.6
        } else {
            false
        };
        if new_group {
            groups.push(std::mem::take(&mut cur));
        }
        cur.push(w);
    }
    if !cur.is_empty() {
        groups.push(cur);
    }

    let mut segs: Vec<Segment> = Vec::new();
    for g in groups {
        let raw = g
            .first()
            .and_then(|w| w.speaker_id.clone())
            .unwrap_or_else(|| "speaker_0".into());
        let mut chunks: Vec<(f64, f64, String, Vec<WordTime>)> = Vec::new();
        let wt: Vec<WordTime> = g
            .iter()
            .map(|w| WordTime {
                text: w.text.clone(),
                start: w.start,
                end: w.end,
            })
            .collect();
        chunks.push((
            wt.first().map(|w| w.start).unwrap_or(0.0),
            wt.last().map(|w| w.end).unwrap_or(0.0),
            join_words(&g),
            wt,
        ));
        let mut k = 0usize;
        while k < chunks.len() {
            let (s, e, _, ref wt) = chunks[k];
            if e - s > 30.0 && wt.len() > 2 {
                let mid = (s + e) / 2.0;
                let (left, right): (Vec<WordTime>, Vec<WordTime>) =
                    wt.iter().cloned().partition(|w| w.end <= mid);
                if !left.is_empty() && !right.is_empty() {
                    let lt = left.iter().map(|w| w.text.as_str()).collect::<String>();
                    let rt = right.iter().map(|w| w.text.as_str()).collect::<String>();
                    let ls = left.first().unwrap().start;
                    let le = left.last().unwrap().end;
                    let rs = right.first().unwrap().start;
                    let re = right.last().unwrap().end;
                    chunks[k] = (ls, le, lt, left);
                    chunks.insert(k + 1, (rs, re, rt, right));
                    k += 1;
                    continue;
                }
            }
            k += 1;
        }
        for (s, e, t, wt) in chunks {
            let dur = (e - s).max(0.0);
            let reply = dur <= 1.0 && is_reply_text(&t);
            segs.push(Segment {
                index: segs.len() + 1,
                text: t,
                start: s,
                end: e,
                speaker: pretty_speaker(&raw),
                raw_speaker: raw.clone(),
                is_reply: reply,
                pending: reply,
                word_times: wt,
            });
        }
    }
    segs
}

/// 内部标号 → 展示名：speaker_0 → 说话人 A，speaker_1 → 说话人 B ……
/// 非内部标号（如录音中人工设定的「胡老师」）原样返回。
pub fn pretty_speaker(raw: &str) -> String {
    let Some(n) = raw
        .strip_prefix("speaker_")
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return raw.to_string();
    };
    let letter = (b'A' + (n % 26) as u8) as char;
    if n < 26 {
        format!("说话人 {letter}")
    } else {
        format!("说话人 {letter}{}", n / 26)
    }
}

/// 时间格式：mm:ss 或 hh:mm:ss
pub fn fmt_time(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    let (h, m, ss) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h:02}:{m:02}:{ss:02}")
    } else {
        format!("{m:02}:{ss:02}")
    }
}
