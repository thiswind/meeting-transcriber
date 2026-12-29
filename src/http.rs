//! HTTP 客户端（ureq）：超时、代理、重试与统一错误分类。
use crate::config::Config;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum ApiError {
    /// 401 / 403 鉴权失败
    Auth(String),
    /// 402 额度不足
    Quota(String),
    /// 429 限流
    RateLimited(String),
    /// 其它 HTTP 状态错误
    Status(u16, String),
    /// 传输层错误（超时、连接失败、TLS 等）
    Transport(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Auth(m) => write!(f, "鉴权失败（401/403）：{m}"),
            ApiError::Quota(m) => write!(f, "额度不足（402）：{m}"),
            ApiError::RateLimited(m) => write!(f, "请求过频（429）：{m}"),
            ApiError::Status(c, m) => write!(f, "服务返回错误 {c}：{m}"),
            ApiError::Transport(m) => write!(f, "网络错误：{m}"),
        }
    }
}

impl ApiError {
    /// 是否值得自动重试（限流、5xx、网络抖动）
    pub fn retryable(&self) -> bool {
        match self {
            ApiError::RateLimited(_) | ApiError::Transport(_) => true,
            ApiError::Status(c, _) => *c >= 500,
            _ => false,
        }
    }

    pub fn user_hint(&self) -> &'static str {
        match self {
            ApiError::Auth(_) => "请检查设置中的密钥",
            ApiError::Quota(_) => "请检查账户额度",
            ApiError::RateLimited(_) => "等待后重试",
            ApiError::Status(_, _) => "稍后重试",
            ApiError::Transport(_) => "请检查网络与代理",
        }
    }
}

pub fn agent(cfg: &Config, timeout_secs: u64) -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(timeout_secs))
        .timeout_write(Duration::from_secs(60));
    if cfg.proxy_enabled && !cfg.proxy.trim().is_empty() {
        if let Ok(p) = ureq::Proxy::new(cfg.proxy.trim()) {
            b = b.proxy(p);
        }
    } else {
        b = b.try_proxy_from_env(false);
    }
    b.build()
}

pub fn classify(status: u16, body: &str) -> ApiError {
    let msg = body.chars().take(400).collect::<String>();
    match status {
        401 | 403 => ApiError::Auth(msg),
        402 => ApiError::Quota(msg),
        429 => ApiError::RateLimited(msg),
        c => ApiError::Status(c, msg),
    }
}

/// 将 ureq 错误转为 ApiError。
pub fn map_err(err: ureq::Error) -> ApiError {
    match err {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            classify(code, &body)
        }
        ureq::Error::Transport(t) => ApiError::Transport(t.to_string()),
    }
}
