//! CAM++ 说话人嵌入（E-18 唯一允许的本机模型，27 MiB）与说话人档案匹配。
use crate::fbank;
use ort::session::Session;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 跨会议说话人档案匹配阈值（预研 V2：同人 0.932–0.938，异人 ≤0.668）
pub const PROFILE_MATCH_THRESHOLD: f32 = 0.70;
/// 同一会议内 `scribe_v3` 标号合并候选阈值（2021 校准：0.74 才不过度合并）
pub const SAME_MEETING_MERGE_THRESHOLD: f32 = 0.74;
/// 参与同场标号聚类的最短段长（秒）
pub const MIN_CLUSTER_SEG_SECS: f32 = 1.5;

pub struct Embedder {
    session: Session,
}

fn env_singleton() -> Result<&'static ort::environment::Environment, String> {
    use std::sync::OnceLock;
    static ENV: OnceLock<&'static ort::environment::Environment> = OnceLock::new();
    if let Some(e) = ENV.get() {
        return Ok(*e);
    }
    let e = ort::init()
        .with_name("meeting-transcriber")
        .build()
        .map_err(|e| format!("ort 环境初始化失败: {e}"))?;
    let leaked: &'static _ = Box::leak(Box::new(e));
    let _ = ENV.set(leaked);
    Ok(*ENV.get().unwrap())
}

impl Embedder {
    pub fn new(model_path: &Path) -> Result<Self, String> {
        let env = env_singleton()?;
        let builder = Session::builder(env).map_err(|e| format!("创建会话失败: {e}"))?;
        let mut builder = builder
            .with_intra_threads(2)
            .map_err(|e| format!("设置线程数失败: {e}"))?;
        let session = builder
            .commit_from_file(model_path)
            .map_err(|e| format!("加载 CAM++ 模型失败 ({}): {e}", model_path.display()))?;
        Ok(Embedder { session })
    }

    /// 从 16 kHz 单声道 f32 PCM 计算 192 维说话人嵌入（已 L2 归一化）。
    pub fn embed(&mut self, pcm: &[f32]) -> Result<Vec<f32>, String> {
        let (t, flat) = fbank::fbank(pcm);
        if t == 0 {
            return Err("音频过短".into());
        }
        let shape = vec![1i64, t as i64, fbank::NUM_MEL as i64];
        let tensor = ort::value::Tensor::from_array((shape, flat))
            .map_err(|e| format!("输入张量构造失败: {e}"))?;
        let outputs = self
            .session
            .run(ort::inputs![tensor])
            .map_err(|e| format!("CAM++ 推理失败: {e}"))?;
        let (_, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("输出张量读取失败: {e}"))?;
        if data.len() != 192 {
            return Err(format!("嵌入维度异常: {}", data.len()));
        }
        Ok(l2_normalize(data.to_vec()))
    }
}

pub fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let n: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 1e-12 {
        for x in v.iter_mut() {
            *x /= n;
        }
    }
    v
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na < 1e-12 || nb < 1e-12 {
        return 0.0;
    }
    dot / (na * nb)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpeakerProfile {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// 说话人嵌入（L2 归一化，192 维）
    pub embeddings: Vec<Vec<f32>>,
    /// 出现过的会议（工作目录名）
    #[serde(default)]
    pub meetings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ProfileBook {
    pub speakers: Vec<SpeakerProfile>,
}

impl ProfileBook {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self).unwrap_or_default())
    }

    /// 用嵌入查询最像的已有档案；低于阈值返回 None（只给候选提示，不自动合并）。
    pub fn best_match(&self, emb: &[f32]) -> Option<(String, f32)> {
        let mut best: Option<(String, f32)> = None;
        for sp in &self.speakers {
            let sim = sp
                .embeddings
                .iter()
                .map(|e| cosine(emb, e))
                .fold(f32::MIN, f32::max);
            if sim >= PROFILE_MATCH_THRESHOLD
                && best.as_ref().map(|(_, b)| sim > *b).unwrap_or(true)
            {
                best = Some((sp.name.clone(), sim));
            }
        }
        best
    }

    pub fn add_embedding(&mut self, name: &str, emb: Vec<f32>, meeting: &str) {
        if let Some(sp) = self.speakers.iter_mut().find(|s| s.name == name) {
            sp.embeddings.push(emb);
            if !sp.meetings.iter().any(|m| m == meeting) {
                sp.meetings.push(meeting.to_string());
            }
        } else {
            self.speakers.push(SpeakerProfile {
                name: name.to_string(),
                aliases: vec![],
                embeddings: vec![emb],
                meetings: vec![meeting.to_string()],
            });
        }
    }

    /// 把档案中的旧名改为新名；若新名已有档案则合并两份声纹嵌入（同人合并）。
    /// 返回是否命中旧档案。旧名保留在 aliases 中以便追溯。
    pub fn rename_speaker(&mut self, old: &str, new: &str) -> bool {
        if old == new {
            return self.speakers.iter().any(|s| s.name == old);
        }
        let Some(idx) = self.speakers.iter().position(|s| s.name == old) else {
            return false;
        };
        let old_profile = self.speakers.remove(idx);
        if let Some(target) = self.speakers.iter_mut().find(|s| s.name == new) {
            target.embeddings.extend(old_profile.embeddings);
            for m in old_profile.meetings {
                if !target.meetings.iter().any(|x| x == &m) {
                    target.meetings.push(m);
                }
            }
            if !target.aliases.iter().any(|a| a == old) {
                target.aliases.push(old.to_string());
            }
            for a in old_profile.aliases {
                if a != new && !target.aliases.iter().any(|x| x == &a) {
                    target.aliases.push(a);
                }
            }
        } else {
            let mut p = old_profile;
            p.name = new.to_string();
            if !p.aliases.iter().any(|a| a == old) {
                p.aliases.push(old.to_string());
            }
            self.speakers.push(p);
        }
        true
    }
}

/// 定位 CAM++ 模型：优先应用包内 Resources，其次开发目录 assets/。
pub fn find_model() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("campplus.onnx"));
            candidates.push(dir.join("../Resources/campplus.onnx"));
            candidates.push(dir.join("Resources/campplus.onnx"));
        }
    }
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        candidates.push(PathBuf::from(manifest).join("assets/campplus.onnx"));
    }
    candidates.push(PathBuf::from("assets/campplus.onnx"));
    candidates.into_iter().find(|p| p.exists())
}
