//! 应用配置：默认值（编译期从本机 ~/.env 注入）+ 本机配置文件覆盖 + 环境变量覆盖。
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

include!(concat!(env!("OUT_DIR"), "/defaults.rs"));

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    /// 语音识别（Apinexus.pro，OpenAI 兼容路径）
    pub asr_base_url: String,
    pub asr_api_key: String,
    pub asr_model: String,
    /// 文本处理（DeepSeek 官方）
    pub llm_base_url: String,
    pub llm_api_key: String,
    pub llm_model: String,
    /// HTTP 代理地址
    pub proxy: String,
    /// 是否启用代理：默认 false 直连；勾选后才经 proxy 转发
    #[serde(default)]
    pub proxy_enabled: bool,
    /// 用户数据目录（会议记录根）
    pub data_root: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            asr_base_url: DEFAULT_ASR_BASE_URL.to_string(),
            asr_api_key: DEFAULT_ASR_API_KEY.to_string(),
            asr_model: DEFAULT_ASR_MODEL.to_string(),
            llm_base_url: DEFAULT_LLM_BASE_URL.to_string(),
            llm_api_key: DEFAULT_LLM_API_KEY.to_string(),
            llm_model: DEFAULT_LLM_MODEL.to_string(),
            proxy: DEFAULT_PROXY.to_string(),
            proxy_enabled: false,
            data_root: default_data_root(),
        }
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."))
}

pub fn default_data_root() -> String {
    home_dir()
        .join("Documents/会议录音")
        .to_string_lossy()
        .to_string()
}

pub fn config_path() -> PathBuf {
    home_dir().join("Library/Application Support/MeetingTranscriber/config.json")
}

impl Config {
    /// 读取配置：默认值 → 配置文件覆盖 → 环境变量覆盖。
    pub fn load() -> Self {
        let mut cfg = Config::default();
        if let Ok(text) = std::fs::read_to_string(config_path()) {
            if let Ok(mut saved) = serde_json::from_str::<Config>(&text) {
                // 旧版本默认目录 ~/会议记录 自动迁移到新的会议录音归档区
                let legacy = home_dir().join("会议记录").to_string_lossy().to_string();
                if saved.data_root.trim().is_empty() || saved.data_root == legacy {
                    saved.data_root = cfg.data_root.clone();
                }
                cfg = saved;
            }
        }
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(v) = env("MEETING_TRANSCRIBER_PROXY") {
            cfg.proxy = v;
            cfg.proxy_enabled = true;
        }
        if let Some(v) = env("MEETING_TRANSCRIBER_DATA_ROOT") {
            cfg.data_root = v;
        }
        // 旧版本把术语表/说话人档案放在 ~/会议记录 根目录，首次运行时迁移到应用支持目录
        let legacy_dir = home_dir().join("会议记录");
        for name in ["术语表.md", "说话人档案.json"] {
            let dst = Self::support_dir().join(name);
            let src = legacy_dir.join(name);
            if !dst.exists() && src.exists() {
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::copy(&src, &dst);
            }
        }
        cfg
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self).unwrap_or_default();
        std::fs::write(&path, text)
    }

    pub fn data_root_path(&self) -> PathBuf {
        PathBuf::from(&self.data_root)
    }

    pub fn support_dir() -> PathBuf {
        config_path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// 术语表与说话人档案放应用支持目录，不污染会议录音归档区。
    pub fn glossary_path(&self) -> PathBuf {
        Self::support_dir().join("术语表.md")
    }

    pub fn profiles_path(&self) -> PathBuf {
        Self::support_dir().join("说话人档案.json")
    }
}

/// 配置掩码显示（设置页用）。
pub fn mask_secret(s: &str) -> String {
    if s.len() <= 8 {
        return "*".repeat(s.len());
    }
    let head: String = s.chars().take(5).collect();
    let tail: String = s.chars().rev().take(4).collect::<String>().chars().rev().collect();
    format!("{head}…{tail}")
}
