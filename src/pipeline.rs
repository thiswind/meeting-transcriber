//! 处理管线：解码 → 声学层 → 转写 → 首轮语音段 → 嵌入/合场候选 → 上下文复查 → 术语表 → 成稿。
//! 每个阶段的结果落盘到工作目录的 `中间文件/`，可由任一阶段之后向下重跑（E-08）。
use crate::asr::{self, TranscriptResponse};
use crate::config::Config;
use crate::decode;
use crate::embed::{cosine, Embedder, ProfileBook, MIN_CLUSTER_SEG_SECS, SAME_MEETING_MERGE_THRESHOLD};
use crate::glossary;
use crate::revise::{self, ReviseOutcome, Utterance};
use crate::segment::{self, AcousticTracker, Segment};
use crate::http::ApiError;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Workspace {
    pub root: PathBuf,
}

impl Workspace {
    pub fn new(data_root: &Path, name: &str) -> Self {
        Workspace {
            root: data_root.join(name),
        }
    }

    pub fn audio_path(&self) -> PathBuf {
        self.root.join("原始录音.m4a")
    }
    /// 原始录音文件：录音生成的是 `原始录音.m4a`；导入的文件保留原扩展名（`原始录音.<ext>`）。
    pub fn any_audio_path(&self) -> Option<PathBuf> {
        let m4a = self.audio_path();
        if m4a.exists() {
            return Some(m4a);
        }
        let rd = std::fs::read_dir(&self.root).ok()?;
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let Some(fname) = p.file_name() else {
                continue;
            };
            if fname.to_string_lossy().starts_with("原始录音.") {
                return Some(p);
            }
        }
        None
    }
    pub fn inter_dir(&self) -> PathBuf {
        self.root.join("中间文件")
    }
    pub fn pcm_path(&self) -> PathBuf {
        self.inter_dir().join("00-16k单声道.pcm")
    }
    pub fn md_path(&self) -> PathBuf {
        self.root.join("会议记录.md")
    }
    pub fn ensure(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.inter_dir())
    }
}

pub struct PipelineOptions {
    /// 是否保留第一阶段之前的中间产物（重跑时复用）
    pub reuse_decode: bool,
    pub reuse_asr: bool,
}

impl Default for PipelineOptions {
    fn default() -> Self {
        PipelineOptions {
            reuse_decode: false,
            reuse_asr: false,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct EmbeddingRecord {
    pub raw_speaker: String,
    pub start: f64,
    pub end: f64,
    pub embedding: Vec<f32>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct MergeCandidate {
    pub a: String,
    pub b: String,
    pub similarity: f32,
    pub note: String,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
pub struct SpeakerSummary {
    pub raw_speaker: String,
    pub display: String,
    pub segments: usize,
    pub seconds: f64,
}

pub struct PipelineResult {
    pub workspace: PathBuf,
    pub segments: usize,
    pub speakers: usize,
    pub duration_secs: f64,
    pub md_path: PathBuf,
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text = serde_json::to_string_pretty(value).map_err(|e| format!("序列化失败: {e}"))?;
    std::fs::write(path, text).map_err(|e| format!("写入失败 {}: {e}", path.display()))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 运行完整管线。`progress` 用于向界面回报阶段文本。
pub fn run(
    cfg: &Config,
    ws: &Workspace,
    opts: &PipelineOptions,
    progress: &mut dyn FnMut(&str),
) -> Result<PipelineResult, String> {
    ws.ensure().map_err(|e| format!("创建工作目录失败: {e}"))?;
    let audio = ws
        .any_audio_path()
        .ok_or_else(|| format!("找不到音频文件：{}", ws.audio_path().display()))?;

    // ---------- 阶段 0：解码为 16 kHz 单声道 + 声学特征（流式落盘） ----------
    let mut tracker = AcousticTracker::new(16_000);
    let mut duration = 0.0f64;
    if opts.reuse_decode && ws.pcm_path().exists() {
        progress("复用已解码的 16 kHz PCM");
        if let Ok(len) = std::fs::metadata(ws.pcm_path()) {
            duration = len.len() as f64 / 4.0 / 16000.0;
        }
    } else {
        progress("解码音频为 16 kHz 单声道…");
        let pcm_path = ws.pcm_path();
        let _ = std::fs::remove_file(&pcm_path);
        let mut written = 0usize;
        decode::decode_stream(&audio, &mut |chunk| {
            tracker.push(chunk);
            if let Err(e) = decode::append_pcm(&pcm_path, chunk) {
                eprintln!("写入 PCM 失败: {e}");
            }
            written += chunk.len();
        })?;
        duration = written as f64 / 16000.0;
    }
    let silence = tracker.silence_report();
    write_json(&ws.inter_dir().join("01-静音边界.json"), &silence)?;
    let changes = tracker.change_candidates();
    write_json(&ws.inter_dir().join("02-说话人变更候选.json"), &changes)?;
    progress(&format!(
        "解码完成：{:.1} 分钟，静音区 {} 个，变更候选 {} 个",
        duration / 60.0,
        silence.regions.len(),
        changes.len()
    ));

    // ---------- 阶段 1：转写（scribe_v3，整文件一次） ----------
    let asr_path = ws.inter_dir().join("03-转写-原始响应.json");
    let transcript: TranscriptResponse = if opts.reuse_asr && asr_path.exists() {
        progress("复用已落盘的转写结果");
        read_json(&asr_path).ok_or_else(|| "转写缓存损坏".to_string())?
    } else {
        let terms = glossary::load(&cfg.glossary_path());
        let keyterms = glossary::keyterms(&terms);
        progress(&format!("术语表 {} 条，作为 keyterms 上传", keyterms.len()));
        let t0 = std::time::Instant::now();
        let resp = asr::transcribe_file(cfg, &audio, &keyterms, progress)
            .map_err(|e| describe_error(&e))?;
        progress(&format!(
            "转写完成：{:.1} 秒耗时，{} 个词级时间戳，时长 {:.1} 分钟",
            t0.elapsed().as_secs_f64(),
            resp.words.len(),
            resp.audio_duration_secs.unwrap_or(duration) / 60.0
        ));
        write_json(&asr_path, &resp)?;
        resp
    };
    write_json(
        &ws.inter_dir().join("04-转写-合并.json"),
        &serde_json::json!({
            "words": transcript.words.len(),
            "audio_duration_secs": transcript.audio_duration_secs,
            "language_code": transcript.language_code,
            "source": "03-转写-原始响应.json"
        }),
    )?;

    finalize_from_words(cfg, ws, &transcript.words, duration, progress)
}

/// 从词级转写结果继续：首轮语音段 → 说话人嵌入与合并候选 → DeepSeek 上下文复查 → 术语表 → 成稿。
/// 离线整文件链路与录音中的分批转写链路共用此入口（实时链路在停止录音后进入）。
pub fn finalize_from_words(
    cfg: &Config,
    ws: &Workspace,
    words: &[crate::asr::Word],
    duration: f64,
    progress: &mut dyn FnMut(&str),
) -> Result<PipelineResult, String> {
    // ---------- 阶段 2：首轮语音段 ----------
    let mut segs = segment::build_first_pass_segments(words);
    write_json(&ws.inter_dir().join("05-首轮语音段.json"), &segs)?;
    progress(&format!("首轮语音段 {} 段", segs.len()));

    // ---------- 阶段 3：说话人嵌入 + 同场标号合并候选 + 跨会议档案候选 ----------
    let mut profiles = ProfileBook::load(&cfg.profiles_path());
    let mut embeddings: Vec<EmbeddingRecord> = Vec::new();
    let mut merge_candidates: Vec<MergeCandidate> = Vec::new();
    let mut profile_hints: Vec<(String, String, f32)> = Vec::new();
    if let Some(model) = crate::embed::find_model() {
        progress("加载 CAM++ 说话人嵌入模型…");
        match Embedder::new(&model) {
            Ok(mut emb) => {
                let mut done = 0usize;
                let total = segs.len();
                for seg in &segs {
                    let dur = seg.end - seg.start;
                    if dur < MIN_CLUSTER_SEG_SECS as f64 {
                        continue;
                    }
                    let pcm = decode::read_pcm_slice(&ws.pcm_path(), seg.start, seg.end)?;
                    if pcm.is_empty() {
                        continue;
                    }
                    if let Ok(v) = emb.embed(&pcm) {
                        embeddings.push(EmbeddingRecord {
                            raw_speaker: seg.raw_speaker.clone(),
                            start: seg.start,
                            end: seg.end,
                            embedding: v,
                        });
                    }
                    done += 1;
                    if done % 20 == 0 || done == total {
                        progress(&format!("说话人嵌入 {done}/{total} 段"));
                    }
                }
                // 同场标号合并候选：先按标号聚合（每个标号的嵌入均值，仅对 >=1.5 s 段）
                let mut by_speaker: std::collections::BTreeMap<String, Vec<Vec<f32>>> =
                    std::collections::BTreeMap::new();
                for e in &embeddings {
                    by_speaker
                        .entry(e.raw_speaker.clone())
                        .or_default()
                        .push(e.embedding.clone());
                }
                let mut centroids: Vec<(String, Vec<f32>, usize)> = Vec::new();
                for (sp, list) in &by_speaker {
                    let mut sum = vec![0.0f32; 192];
                    for v in list {
                        for (i, x) in v.iter().enumerate() {
                            sum[i] += x;
                        }
                    }
                    for x in sum.iter_mut() {
                        *x /= list.len() as f32;
                    }
                    let c = crate::embed::l2_normalize(sum);
                    centroids.push((sp.clone(), c, list.len()));
                }
                // 平均连接聚类（阈值 0.74），只生成候选、不自动合并
                let mut clusters: Vec<Vec<usize>> = (0..centroids.len()).map(|i| vec![i]).collect();
                loop {
                    let mut best: Option<(usize, usize, f32)> = None;
                    for i in 0..clusters.len() {
                        for j in (i + 1)..clusters.len() {
                            let mut sim_sum = 0.0f32;
                            let mut n = 0usize;
                            for &a in &clusters[i] {
                                for &b in &clusters[j] {
                                    sim_sum += cosine(&centroids[a].1, &centroids[b].1);
                                    n += 1;
                                }
                            }
                            let avg = sim_sum / n.max(1) as f32;
                            if avg >= SAME_MEETING_MERGE_THRESHOLD
                                && best.map(|(_, _, b)| avg > b).unwrap_or(true)
                            {
                                best = Some((i, j, avg));
                            }
                        }
                    }
                    match best {
                        Some((i, j, sim)) => {
                            let (a, b) = (&centroids[clusters[i][0]], &centroids[clusters[j][0]]);
                            merge_candidates.push(MergeCandidate {
                                a: a.0.clone(),
                                b: b.0.clone(),
                                similarity: sim,
                                note: "平均连接聚类候选，仅提示，需按称呼语或人工确认后合并".into(),
                            });
                            let merged = clusters[j].clone();
                            clusters[i].extend(merged);
                            clusters.remove(j);
                        }
                        None => break,
                    }
                }
                // 跨会议档案候选：用每个标号的质心与已有档案比对
                for (sp, c, n) in &centroids {
                    if *n == 0 {
                        continue;
                    }
                    if let Some((name, sim)) = profiles.best_match(c) {
                        profile_hints.push((sp.clone(), name, sim));
                    }
                }
                write_json(
                    &ws.inter_dir().join("08-同场标号合并候选.json"),
                    &serde_json::json!({
                        "threshold": SAME_MEETING_MERGE_THRESHOLD,
                        "min_segment_secs": MIN_CLUSTER_SEG_SECS,
                        "merge_candidates": merge_candidates,
                        "profile_hints": profile_hints.iter().map(|(sp, name, sim)| serde_json::json!({
                            "speaker": sp, "profile": name, "similarity": sim
                        })).collect::<Vec<_>>(),
                        "embeddings": embeddings,
                    }),
                )?;
                let meeting_name = ws
                    .root
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                for (sp, c, _) in &centroids {
                    let display = segment::pretty_speaker(sp);
                    profiles.add_embedding(&display, c.clone(), &meeting_name);
                }
                let _ = profiles.save(&cfg.profiles_path());
            }
            Err(e) => {
                eprintln!("CAM++ 模型加载失败，跳过说话人嵌入阶段: {e}");
                progress(&format!("说话人嵌入跳过：{e}"));
            }
        }
    } else {
        eprintln!("未找到 campplus.onnx，跳过说话人嵌入阶段");
        progress("说话人嵌入跳过：未找到模型");
    }

    // ---------- 阶段 4：上下文复查（DeepSeek），按字符预算分块 ----------
    let speakers: Vec<String> = {
        let mut v: Vec<String> = segs.iter().map(|s| s.raw_speaker.clone()).collect();
        v.sort();
        v.dedup();
        v
    };
    let glossary_now: Vec<String> = glossary::load(&cfg.glossary_path())
        .iter()
        .map(|t| t.term.clone())
        .collect();
    let chunk_budget_chars = 90_000usize; // 约 5.5 万汉字输入，留足思考与输出预算
    let mut chunks: Vec<Vec<&Segment>> = Vec::new();
    let mut cur: Vec<&Segment> = Vec::new();
    let mut cur_chars = 0usize;
    for s in &segs {
        let chars = s.text.chars().count() + 24;
        if cur_chars + chars > chunk_budget_chars && !cur.is_empty() {
            chunks.push(std::mem::take(&mut cur));
            cur_chars = 0;
        }
        cur.push(s);
        cur_chars += chars;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    let review_dir = ws.inter_dir().join("06-上下文复查");
    let _ = std::fs::create_dir_all(&review_dir);
    let mut chunk_outcomes: Vec<ReviseOutcome> = Vec::new();
    for (ci, chunk) in chunks.iter().enumerate() {
        let utts: Vec<Utterance> = chunk
            .iter()
            .map(|s| Utterance {
                idx: s.index,
                start: s.start,
                end: s.end,
                speaker: s.raw_speaker.clone(),
                text: s.text.clone(),
            })
            .collect();
        progress(&format!("上下文复查 块 {}/{}（{} 段）", ci + 1, chunks.len(), utts.len()));
        match revise::revise_chunk(cfg, &utts, &speakers, &glossary_now, progress) {
            Ok(o) => {
                write_json(&review_dir.join(format!("块{:03}.json", ci + 1)), &o)?;
                chunk_outcomes.push(o);
            }
            Err(e) => {
                return Err(format!("上下文复查失败（块 {}）：{}", ci + 1, describe_error(&e)));
            }
        }
    }
    let outcome = revise::merge_outcomes(chunk_outcomes);

    // ---------- 阶段 5：应用复查结果 ----------
    // 1) 称呼语命名：raw_speaker -> 人名
    let mut raw_to_display: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (raw, name) in &outcome.renames {
        raw_to_display.insert(raw.clone(), name.clone());
    }
    for s in segs.iter_mut() {
        if let Some(name) = raw_to_display.get(&s.raw_speaker) {
            s.speaker = name.clone();
        }
    }
    // 2) 逐条修正（文本 / 说话人 / 待确认）
    for fix in &outcome.utterances {
        let Some(idx) = fix.idx else { continue };
        let Some(seg) = segs.iter_mut().find(|s| s.index == idx) else {
            continue;
        };
        if let Some(t) = &fix.text {
            if !t.trim().is_empty() && t.trim() != seg.text.trim() {
                seg.text = t.trim().to_string();
            }
        }
        if let Some(sp) = &fix.speaker {
            if !sp.trim().is_empty() {
                seg.speaker = sp.trim().to_string();
            }
        }
        if fix.is_reply == Some(true) {
            seg.is_reply = true;
        }
        if fix.pending == Some(true) {
            seg.pending = true;
        } else if fix.pending == Some(false) {
            seg.pending = false;
        }
    }
    // 3) 切分边界提示（记录到中间文件，不自动重排）
    write_json(
        &ws.inter_dir().join("07-终稿语音段.json"),
        &segs,
    )?;
    if !outcome.boundaries.is_empty() {
        write_json(
            &ws.inter_dir().join("07a-切分边界建议.json"),
            &outcome.boundaries,
        )?;
    }
    // 4) 术语候选入表
    let meeting_name = ws
        .root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let added_terms = glossary::merge_candidates(
        &cfg.glossary_path(),
        &outcome.terms,
        &format!("{meeting_name}"),
    )
    .unwrap_or(0);
    progress(&format!(
        "复查完成：命名 {} 个说话人，术语候选新增 {} 条",
        raw_to_display.len(),
        added_terms
    ));

    // ---------- 阶段 6：导出 Markdown ----------
    let md = render_markdown(&meeting_name, duration, &segs, &outcome, &merge_candidates, &profile_hints);
    std::fs::write(ws.md_path(), md).map_err(|e| format!("写入成稿失败: {e}"))?;
    let speakers_set: std::collections::BTreeSet<String> =
        segs.iter().map(|s| s.speaker.clone()).collect();
    progress(&format!(
        "已生成：{}（{} 段，{} 位说话人）",
        ws.md_path().display(),
        segs.len(),
        speakers_set.len()
    ));
    Ok(PipelineResult {
        workspace: ws.root.clone(),
        segments: segs.len(),
        speakers: speakers_set.len(),
        duration_secs: duration,
        md_path: ws.md_path(),
    })
}

fn render_markdown(
    meeting_name: &str,
    duration: f64,
    segs: &[Segment],
    outcome: &ReviseOutcome,
    merge_candidates: &[MergeCandidate],
    profile_hints: &[(String, String, f32)],
) -> String {
    let mut s = String::new();
    s.push_str(&format!("# {}\n\n", meeting_name));
    s.push_str(&format!(
        "- 时长：{}\n- 语音段：{}\n- 处理：语音识别 scribe_v3（说话人日志 + 词级时间戳）→ DeepSeek 上下文复查\n\n",
        segment::fmt_time(duration),
        segs.len()
    ));
    if !outcome.summary.is_empty() {
        s.push_str(&format!("## 概要\n\n{}\n\n", outcome.summary));
    }
    s.push_str("## 发言记录\n\n");
    for seg in segs {
        let pending = if seg.pending { "（待确认）" } else { "" };
        let reply = if seg.is_reply { "（应答）" } else { "" };
        s.push_str(&format!(
            "- **{}** {}：{}{}{}\n",
            segment::fmt_time(seg.start),
            seg.speaker,
            seg.text,
            reply,
            pending
        ));
    }
    if !merge_candidates.is_empty() {
        s.push_str("\n## 说话人标号合并候选\n\n");
        for c in merge_candidates {
            s.push_str(&format!(
                "- {} 与 {}：余弦 {:.2}（未自动合并，请按称呼语或人工确认）\n",
                c.a, c.b, c.similarity
            ));
        }
    }
    if !profile_hints.is_empty() {
        s.push_str("\n## 说话人档案候选\n\n");
        for (sp, name, sim) in profile_hints {
            s.push_str(&format!(
                "- {} 可能对应档案「{}」（余弦 {:.2}）\n",
                sp, name, sim
            ));
        }
    }
    s
}

/// 对已完成会议修改说话人显示名：全量同步终稿语音段（07）、首轮语音段（05）、成稿 Markdown、
/// 实时发言流（若存在）与说话人档案库。若新名与本场另一位说话人重名，则视为同一人合并。
/// 返回被修改的终稿段数。
pub fn rename_speaker_in_meeting(
    cfg: &Config,
    ws: &Workspace,
    old: &str,
    new: &str,
) -> Result<usize, String> {
    let old = old.trim();
    let new = new.trim();
    if old.is_empty() || new.is_empty() {
        return Err("说话人名称不能为空".into());
    }
    if old == new {
        return Ok(0);
    }
    let seg_path = ws.inter_dir().join("07-终稿语音段.json");
    let md_path = ws.md_path();
    if !seg_path.exists() && !md_path.exists() {
        return Err("此会议尚无成稿，无法修改说话人".into());
    }
    let mut changed = 0usize;
    // 07 终稿语音段（必须存在才能改；md 单独存在时也允许改 md）
    if seg_path.exists() {
        let text = std::fs::read_to_string(&seg_path)
            .map_err(|e| format!("读取终稿语音段失败：{e}"))?;
        let mut segs: Vec<Segment> = serde_json::from_str(&text)
            .map_err(|e| format!("解析终稿语音段失败：{e}"))?;
        for s in &mut segs {
            if s.speaker == old {
                s.speaker = new.to_string();
                changed += 1;
            }
        }
        write_json(&seg_path, &segs)?;
    }
    // 05 首轮语音段（若存在）：同步显示名
    let first_path = ws.inter_dir().join("05-首轮语音段.json");
    if first_path.exists() {
        if let Ok(text) = std::fs::read_to_string(&first_path) {
            if let Ok(mut segs) = serde_json::from_str::<Vec<Segment>>(&text) {
                let mut touched = false;
                for s in &mut segs {
                    if s.speaker == old {
                        s.speaker = new.to_string();
                        touched = true;
                    }
                }
                if touched {
                    write_json(&first_path, &segs)?;
                }
            }
        }
    }
    // 成稿 Markdown：只替换发言行（`- **时间** 名字：`）中的说话人名
    if md_path.exists() {
        let md = std::fs::read_to_string(&md_path).map_err(|e| format!("读取成稿失败：{e}"))?;
        let needle = format!("** {old}：");
        let repl = format!("** {new}：");
        let mut out = String::with_capacity(md.len());
        let mut touched = false;
        for line in md.split_inclusive('\n') {
            if line.starts_with("- **") && line.contains(&needle) {
                out.push_str(&line.replace(&needle, &repl));
                touched = true;
            } else {
                out.push_str(line);
            }
        }
        if touched {
            std::fs::write(&md_path, out).map_err(|e| format!("写入成稿失败：{e}"))?;
        }
    }
    // 实时发言流（中间文件，若存在）：同步显示名
    let live_path = ws.root.join("实时发言流.txt");
    if live_path.exists() {
        if let Ok(text) = std::fs::read_to_string(&live_path) {
            let needle = format!(" {old}：");
            let repl = format!(" {new}：");
            if text.contains(&needle) {
                let _ = std::fs::write(&live_path, text.replace(&needle, &repl));
            }
        }
    }
    // 说话人档案库：旧名 → 新名（新名已存在则合并声纹嵌入）
    let mut book = ProfileBook::load(&cfg.profiles_path());
    if book.rename_speaker(old, new) {
        book.save(&cfg.profiles_path())
            .map_err(|e| format!("写入说话人档案失败：{e}"))?;
    }
    Ok(changed)
}

/// 把任意错误转成界面可读文本。
pub fn describe_error(e: &ApiError) -> String {
    format!("{e}（{}）", e.user_hint())
}
