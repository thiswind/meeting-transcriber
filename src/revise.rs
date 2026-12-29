//! 上下文复查（DeepSeek 官方开放平台，默认模型 deepseek-flash）。
//!
//! 一次处理同时覆盖预研 V2 的五件事：
//! 1) 复查切分点（识别需要拆开或合并的相邻发言）
//! 2) 按称呼语命名说话人
//! 3) 应答段归属（应答者是正在听的那个人，不是连篇讲话的人；不确定标「待确认」）
//! 4) 保真修正（只改同音错字、明显漏字；不改原意、不润色、不总结）
//! 5) 抽取术语候选（会议中专门讲述的概念）
use crate::config::Config;
use crate::http::{agent, map_err, ApiError};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Utterance {
    /// 语音段在终稿中的序号（1 起）
    pub idx: usize,
    pub start: f64,
    pub end: f64,
    pub speaker: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct UtteranceFix {
    #[serde(default)]
    pub idx: Option<usize>,
    /// 修正后的说话人（称呼语命名或重归属后）
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    /// 是否应答段（应答者是在听的人）
    #[serde(default)]
    pub is_reply: Option<bool>,
    /// 归属不确定时标「待确认」
    #[serde(default)]
    pub pending: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TermCandidate {
    pub term: String,
    #[serde(default)]
    pub wrong: Vec<String>,
    #[serde(default)]
    pub meaning: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoundaryFix {
    /// 在第 idx 条之后应当切分（拆开原段）
    #[serde(default)]
    pub after_idx: Option<usize>,
    #[serde(default)]
    pub merge_with_next: Option<bool>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ReviseOutcome {
    #[serde(default)]
    pub renames: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub utterances: Vec<UtteranceFix>,
    #[serde(default)]
    pub terms: Vec<TermCandidate>,
    #[serde(default)]
    pub boundaries: Vec<BoundaryFix>,
    #[serde(default)]
    pub summary: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    message: Message,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct Message {
    #[serde(default)]
    content: Option<String>,
}

fn system_prompt() -> &'static str {
    r#"你是学术与工程会议录音的校对助手。输入是按时间排列的语音段，每段带序号、说话人标号、开始/结束秒数和原始识别文本。
请完成五件事，并只输出一个 JSON 对象：

1) renames：根据上下文中的称呼语（例如“胡老师，您看……”“魏经理刚才说……”）判断说话人标号对应的人名。只在有明确称呼依据时才写，例如 {"speaker_2":"胡老师"}；没有依据的标号不要出现在 renames 里。不要猜测。
2) utterances：对需要改动的条目输出修正，字段：idx（整数）、speaker（可选，仅当按上下文判断应归给另一人时写，例如应答段归属）、text（可选，仅当有错字或漏字时写）、is_reply（可选布尔，该段是应答时 true）、pending（可选布尔，归属不确定时 true）。不需要改的条目不要输出。
   - 应答段归属规则：短应答（“对”“嗯”“是的”“好”“行”等）通常来自正在听的人，不是刚连篇讲话的人；若无法确定，保留原说话人并令 pending=true。
   - 保真规则：text 只做最小修正（同音错字、明显漏字、专有名词写法）。禁止改写、润色、缩写、扩写、总结，禁止添加原文没有的内容。口语重复保留。
3) terms：从内容中抽取会议专门讲述的概念、项目名、系统名、指标名、方法名。字段：term（规范写法）、wrong（数组，常见误写，可为空）、meaning（一句话释义）。只抽真正在讨论的术语，不要把普通词当术语。
4) boundaries：仅当相邻两段明显属于不同说话人却被合并、或同一段中混有两人对话需要拆开时输出。字段：after_idx（整数，表示第 idx 段之后应切分）、merge_with_next（布尔，true 表示第 idx 段与下一段应合并）、reason（一句话）。无明显问题时输出空数组。
5) summary：一句话概括这段内容在讨论什么（不超过 60 字）。

输出格式示例（只输出 JSON，不要 markdown 代码块）：
{"renames":{},"utterances":[],"terms":[],"boundaries":[],"summary":""}"#
}

fn user_prompt(utterances: &[Utterance], speakers: &[String], glossary: &[String]) -> String {
    let mut s = String::new();
    s.push_str("已知说话人标号：");
    s.push_str(&speakers.join("、"));
    s.push('\n');
    if !glossary.is_empty() {
        s.push_str("术语表（供参考，不要重复抽取已有术语）：");
        s.push_str(&glossary.iter().take(120).cloned().collect::<Vec<_>>().join("、"));
        s.push('\n');
    }
    s.push_str("语音段：\n");
    for u in utterances {
        s.push_str(&format!(
            "[{}] {} {:.1}-{:.1}s：{}\n",
            u.idx,
            u.speaker,
            u.start,
            u.end,
            u.text.replace('\n', " ")
        ));
    }
    s
}

fn chat_once(
    cfg: &Config,
    sys: &str,
    user: &str,
    max_tokens: u32,
) -> Result<(String, Option<String>), ApiError> {
    let url = format!(
        "{}/chat/completions",
        cfg.llm_base_url.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "model": cfg.llm_model,
        "messages": [
            {"role": "system", "content": sys},
            {"role": "user", "content": user}
        ],
        "max_tokens": max_tokens,
        "temperature": 0.1,
        "response_format": {"type": "json_object"},
        "stream": false
    });
    let agent = agent(cfg, 600);
    let resp = agent
        .post(&url)
        .set("Authorization", &format!("Bearer {}", cfg.llm_api_key))
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
        .map_err(map_err)?;
    let text = resp
        .into_string()
        .map_err(|e| ApiError::Transport(format!("读取响应失败: {e}")))?;
    let parsed: ChatResponse = serde_json::from_str(&text).map_err(|e| {
        let head: String = text.chars().take(200).collect();
        ApiError::Status(200, format!("模型响应解析失败: {e}; 原文: {head}"))
    })?;
    let choice = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| ApiError::Status(200, "模型未返回 choices".into()))?;
    Ok((
        choice.message.content.unwrap_or_default(),
        choice.finish_reason,
    ))
}

fn parse_outcome(content: &str) -> Result<ReviseOutcome, ApiError> {
    let cleaned = content
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    serde_json::from_str::<ReviseOutcome>(cleaned).map_err(|e| {
        let head: String = cleaned.chars().take(200).collect();
        ApiError::Status(200, format!("复查结果 JSON 无效: {e}; 原文: {head}"))
    })
}

/// 对一段连续语音段做上下文复查；输出被截断时自动对半拆分重试（按 idx 顺序）。
pub fn revise_chunk(
    cfg: &Config,
    utterances: &[Utterance],
    speakers: &[String],
    glossary: &[String],
    progress: &mut dyn FnMut(&str),
) -> Result<ReviseOutcome, ApiError> {
    if utterances.is_empty() {
        return Ok(ReviseOutcome::default());
    }
    let sys = system_prompt();
    let user = user_prompt(utterances, speakers, glossary);
    let mut attempts = 0;
    loop {
        attempts += 1;
        progress(&format!(
            "DeepSeek 复查 {} 段（约 {} 字）{}",
            utterances.len(),
            user.chars().count(),
            if attempts > 1 {
                format!("，第 {attempts} 次")
            } else {
                String::new()
            }
        ));
        match chat_once(cfg, sys, &user, 128000) {
            Ok((content, finish)) => {
                if content.trim().is_empty() {
                    if attempts < 3 {
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                    return Err(ApiError::Status(
                        200,
                        "模型返回空内容（可能 max_tokens 不足或输入过长）".into(),
                    ));
                }
                if finish.as_deref() == Some("length") && utterances.len() > 12 {
                    // 输出被截断：对半拆分后分别复查再合并
                    let mid = utterances.len() / 2;
                    progress("输出被截断，拆成两半分别复查");
                    let mut left = revise_chunk(
                        cfg,
                        &utterances[..mid],
                        speakers,
                        glossary,
                        progress,
                    )?;
                    let right = revise_chunk(
                        cfg,
                        &utterances[mid..],
                        speakers,
                        glossary,
                        progress,
                    )?;
                    left.renames.extend(right.renames);
                    left.utterances.extend(right.utterances);
                    left.terms.extend(right.terms);
                    left.boundaries.extend(right.boundaries);
                    if left.summary.is_empty() {
                        left.summary = right.summary;
                    }
                    return Ok(left);
                }
                match parse_outcome(&content) {
                    Ok(o) => return Ok(o),
                    Err(e) => {
                        if attempts < 3 {
                            progress(&format!("复查结果解析失败，重试：{e}"));
                            std::thread::sleep(Duration::from_secs(2));
                            continue;
                        }
                        return Err(e);
                    }
                }
            }
            Err(e) => {
                if attempts < 3 && e.retryable() {
                    std::thread::sleep(Duration::from_secs(2 * attempts as u64));
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// 将多段复查结果合并。
pub fn merge_outcomes(list: Vec<ReviseOutcome>) -> ReviseOutcome {
    let mut out = ReviseOutcome::default();
    for o in list {
        for (k, v) in o.renames {
            out.renames.entry(k).or_insert(v);
        }
        out.utterances.extend(o.utterances);
        out.terms.extend(o.terms);
        out.boundaries.extend(o.boundaries);
        if !o.summary.is_empty() {
            if !out.summary.is_empty() {
                out.summary.push(' ');
            }
            out.summary.push_str(&o.summary);
        }
    }
    out
}

/// 连通性测试。
pub fn check_llm(cfg: &Config) -> Result<String, ApiError> {
    let url = format!(
        "{}/chat/completions",
        cfg.llm_base_url.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "model": cfg.llm_model,
        "messages": [{"role":"user","content":"回复：连通"}],
        "max_tokens": 32,
        "stream": false
    });
    let agent = agent(cfg, 60);
    let resp = agent
        .post(&url)
        .set("Authorization", &format!("Bearer {}", cfg.llm_api_key))
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
        .map_err(map_err)?;
    let text = resp
        .into_string()
        .map_err(|e| ApiError::Transport(format!("读取响应失败: {e}")))?;
    let parsed: ChatResponse = serde_json::from_str(&text)
        .map_err(|e| ApiError::Status(200, format!("响应解析失败: {e}")))?;
    let content = parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .unwrap_or_default();
    Ok(format!("{} 可用（回复：{}）", cfg.llm_model, content.trim().chars().take(20).collect::<String>()))
}
