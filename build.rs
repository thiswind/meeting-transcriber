//! 默认配置注入：从本机 ~/.env 读取接口地址、模型名与密钥，在编译期写入二进制。
//! 注意：密钥只进二进制，不进仓库（见 .gitignore 与 V9）。
use std::fs;
use std::path::PathBuf;

fn parse_env(text: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            map.insert(k.trim().to_string(), v.to_string());
        }
    }
    map
}

fn main() {
    let home = std::env::var("HOME").unwrap_or_default();
    let env_path = PathBuf::from(&home).join(".env");
    println!("cargo:rerun-if-changed={}", env_path.display());
    let map = fs::read_to_string(&env_path)
        .map(|t| parse_env(&t))
        .unwrap_or_default();

    let get = |key: &str, default: &str| -> String {
        map.get(key).cloned().unwrap_or_else(|| default.to_string())
    };
    let mut out = String::new();
    out.push_str("pub const DEFAULT_ASR_BASE_URL: &str = ");
    out.push_str(&format!("{:?};\n", get("APINEX_BASE_URL_OPENAI", "https://apinexus.pro/v1")));
    out.push_str("pub const DEFAULT_ASR_API_KEY: &str = ");
    out.push_str(&format!("{:?};\n", get("APINEX_API_KEY", "")));
    out.push_str("pub const DEFAULT_ASR_MODEL: &str = ");
    out.push_str(&format!("{:?};\n", get("APINEX_MODEL_WHISPER", "scribe_v3")));
    out.push_str("pub const DEFAULT_LLM_BASE_URL: &str = ");
    out.push_str(&format!("{:?};\n", get("DEEPSEEK_BASE_URL_OPENAI", "https://api.deepseek.com")));
    out.push_str("pub const DEFAULT_LLM_API_KEY: &str = ");
    out.push_str(&format!("{:?};\n", get("DEEPSEEK_API_KEY", "")));
    out.push_str("pub const DEFAULT_LLM_MODEL: &str = ");
    out.push_str(&format!("{:?};\n", get("DEEPSEEK_MODEL_FLASH", "deepseek-flash")));
    out.push_str("pub const DEFAULT_PROXY: &str = ");
    out.push_str(&format!("{:?};\n", get("PROXY_HTTP", "")));

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("defaults.rs"), out).expect("write defaults.rs");
}
