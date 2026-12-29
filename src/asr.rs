//! 转录客户端：Apinexus.pro 的 OpenAI 兼容路径（默认模型 scribe_v3）。
use crate::config::Config;
use crate::http::{agent, map_err, ApiError};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Word {
    pub text: String,
    pub start: f64,
    pub end: f64,
    #[serde(default)]
    pub speaker_id: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub logprob: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TranscriptResponse {
    #[serde(default)]
    pub language_code: Option<String>,
    #[serde(default)]
    pub language_probability: Option<f64>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub words: Vec<Word>,
    #[serde(default)]
    pub transcription_id: Option<String>,
    #[serde(default)]
    pub audio_duration_secs: Option<f64>,
}

fn sanitize_keyterms(keyterms: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in keyterms {
        let s = k.trim();
        if s.is_empty() {
            continue;
        }
        let s: String = s.chars().take(50).collect();
        if !out.contains(&s) {
            out.push(s);
        }
        if out.len() >= 1000 {
            break;
        }
    }
    out
}

fn multipart_body(
    boundary: &str,
    filename: &str,
    audio: &[u8],
    fields: &[(&str, &str)],
    keyterms: &[String],
) -> Vec<u8> {
    let mut body: Vec<u8> = Vec::with_capacity(audio.len() + 4096);
    let push = |body: &mut Vec<u8>, s: &str| body.extend_from_slice(s.as_bytes());

    for (k, v) in fields {
        push(&mut body, &format!("--{boundary}\r\n"));
        push(&mut body, &format!("Content-Disposition: form-data; name=\"{k}\"\r\n\r\n"));
        push(&mut body, v);
        push(&mut body, "\r\n");
    }
    for k in keyterms {
        push(&mut body, &format!("--{boundary}\r\n"));
        push(
            &mut body,
            "Content-Disposition: form-data; name=\"keyterms\"\r\n\r\n",
        );
        push(&mut body, k);
        push(&mut body, "\r\n");
    }
    push(&mut body, &format!("--{boundary}\r\n"));
    push(
        &mut body,
        &format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {}\r\n\r\n",
            content_type_for(filename)
        ),
    );
    body.extend_from_slice(audio);
    push(&mut body, "\r\n");
    push(&mut body, &format!("--{boundary}--\r\n"));
    body
}

fn content_type_for(filename: &str) -> &'static str {
    match filename.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        _ => "application/octet-stream",
    }
}

fn new_boundary() -> String {
    format!(
        "----MeetingTranscriber{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

fn post_once(
    cfg: &Config,
    url: &str,
    audio: &[u8],
    filename: &str,
    keyterms: &[String],
) -> Result<TranscriptResponse, ApiError> {
    let boundary = new_boundary();
    let fields = [
        ("model", cfg.asr_model.as_str()),
        ("diarize", "true"),
        ("timestamps_granularity", "word"),
        ("language_code", "zho"),
    ];
    let body = multipart_body(&boundary, filename, audio, &fields, keyterms);
    let agent = agent(cfg, 1200);
    let resp = agent
        .post(url)
        .set("Authorization", &format!("Bearer {}", cfg.asr_api_key))
        .set(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .send_bytes(&body)
        .map_err(map_err)?;
    let text = resp
        .into_string()
        .map_err(|e| ApiError::Transport(format!("读取响应失败: {e}")))?;
    serde_json::from_str::<TranscriptResponse>(&text).map_err(|e| {
        let head: String = text.chars().take(300).collect();
        ApiError::Status(200, format!("响应解析失败: {e}; 原文: {head}"))
    })
}

/// 上传一个音频文件并返回整文件转写结果。
/// 单请求即可覆盖 15 小时 / 5 GB 以内（2021 年 100 分钟真实录音实测 197 秒返回）。
pub fn transcribe_file(
    cfg: &Config,
    audio_path: &Path,
    keyterms: &[String],
    progress: &mut dyn FnMut(&str),
) -> Result<TranscriptResponse, ApiError> {
    let audio = std::fs::read(audio_path)
        .map_err(|e| ApiError::Transport(format!("读取音频失败 {}: {e}", audio_path.display())))?;
    // 上传文件名用 ASCII，避免服务端对非 ASCII 文件名的解析问题（2021 校准实测中文名会被拒）
    let filename = match audio_path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("wav") => "audio.wav".to_string(),
        Some("mp3") => "audio.mp3".to_string(),
        Some("m4a") => "audio.m4a".to_string(),
        _ => "audio.bin".to_string(),
    };
    transcribe_inner(cfg, &audio, &filename, keyterms, progress)
}

/// 直接上传内存中的音频字节（实时转写用：每个切出的语音片段编码为 WAV 后调用）。
/// `filename` 必须是 ASCII 名（如 `audio.wav`），同时决定 multipart 的 Content-Type。
pub fn transcribe_bytes(
    cfg: &Config,
    audio: &[u8],
    filename: &str,
    keyterms: &[String],
    progress: &mut dyn FnMut(&str),
) -> Result<TranscriptResponse, ApiError> {
    transcribe_inner(cfg, audio, filename, keyterms, progress)
}

fn transcribe_inner(
    cfg: &Config,
    audio: &[u8],
    filename: &str,
    keyterms: &[String],
    progress: &mut dyn FnMut(&str),
) -> Result<TranscriptResponse, ApiError> {
    let url = format!(
        "{}/audio/transcriptions",
        cfg.asr_base_url.trim_end_matches('/')
    );
    let kt = sanitize_keyterms(keyterms);
    let mut use_keyterms = !kt.is_empty();
    let mut attempts = 0;

    loop {
        attempts += 1;
        progress(&format!(
            "上传中：{:.1} MB{}",
            audio.len() as f64 / 1_048_576.0,
            if attempts > 1 {
                format!("（第 {attempts} 次尝试）")
            } else {
                String::new()
            }
        ));
        let active: &[String] = if use_keyterms { &kt } else { &[] };
        match post_once(cfg, &url, audio, filename, active) {
            Ok(r) => return Ok(r),
            Err(err) => {
                // keyterms 被服务端拒绝时退化为不带 keyterms 再试
                if use_keyterms {
                    if let ApiError::Status(400, ref msg) = err {
                        if msg.contains("keyword") || msg.contains("keyterm") {
                            progress("keyterms 被服务端拒绝，去掉术语提示后重试");
                            use_keyterms = false;
                            continue;
                        }
                    }
                }
                if attempts < 3 && err.retryable() {
                    std::thread::sleep(Duration::from_secs(2 * attempts as u64));
                    continue;
                }
                return Err(err);
            }
        }
    }
}

/// 连通性测试：读取模型列表并核对当前模型是否存在。
pub fn check_auth(cfg: &Config) -> Result<String, ApiError> {
    let agent = agent(cfg, 30);
    let url = format!("{}/models", cfg.asr_base_url.trim_end_matches('/'));
    let resp = agent
        .get(&url)
        .set("Authorization", &format!("Bearer {}", cfg.asr_api_key))
        .call()
        .map_err(map_err)?;
    let text = resp
        .into_string()
        .map_err(|e| ApiError::Transport(format!("读取响应失败: {e}")))?;
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    let names: Vec<String> = v
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        Ok(format!("接口可达；当前模型 {}", cfg.asr_model))
    } else {
        let hit = names.iter().any(|n| n == &cfg.asr_model);
        Ok(format!(
            "接口可达；模型 {} 个；{}",
            names.len(),
            if hit {
                format!("已找到 {}", cfg.asr_model)
            } else {
                format!("未见 {}（例如：{}）", cfg.asr_model, names.iter().take(5).cloned().collect::<Vec<_>>().join(", "))
            }
        ))
    }
}
