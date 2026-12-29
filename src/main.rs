//! 会议录音转写（Meeting Transcriber）入口：
//! - 无参数：启动 AppKit 图形界面
//! - `--selftest`：验证 CAM++ 说话人嵌入与参考结果一致（V12）
//! - `--pipeline <音频> <工作目录名> [--reuse-asr] [--reuse-decode]`：命令行跑完整处理管线
mod asr;
mod config;
mod decode;
mod embed;
mod fbank;
mod glossary;
mod http;
mod pipeline;
mod realtime;
mod recorder;
mod revise;
mod segment;
mod ui;

use config::Config;
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = if args.is_empty() {
        ui::run()
    } else {
        match args[0].as_str() {
            "--selftest" => cmd_selftest(),
            "--pipeline" => cmd_pipeline(&args[1..]),
            "--simulate-realtime" => cmd_simulate_realtime(&args[1..]),
            "--check" => cmd_check(),
            "--rename-speaker" => cmd_rename_speaker(&args[1..]),
            other => {
                eprintln!("未知参数：{other}");
                2
            }
        }
    };
    std::process::exit(code);
}

fn load_f32_raw(path: &str) -> Result<Vec<f32>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取 {path} 失败: {e}"))?;
    if bytes.len() % 4 != 0 {
        return Err(format!("{path} 字节数不是 4 的倍数"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for c in bytes.chunks_exact(4) {
        out.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
    }
    Ok(out)
}

fn cmd_selftest() -> i32 {
    let model = match embed::find_model() {
        Some(p) => p,
        None => {
            eprintln!("未找到 campplus.onnx");
            return 1;
        }
    };
    println!("模型：{}", model.display());
    let pcm = match load_f32_raw("/tmp/clip.f32raw") {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let reference = match load_f32_raw("/tmp/emb_sherpa.f32raw") {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut emb = match embed::Embedder::new(&model) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let t0 = std::time::Instant::now();
    let v = match emb.embed(&pcm) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let raw_cos = embed::cosine(&v, &reference);
    let norm_cos = embed::cosine(&embed::l2_normalize(v.clone()), &embed::l2_normalize(reference.clone()));
    println!(
        "嵌入维度 {}，耗时 {} ms，与参考余弦 raw={:.5} normalized={:.5}",
        v.len(),
        t0.elapsed().as_millis(),
        raw_cos,
        norm_cos
    );
    if norm_cos > 0.999 {
        println!("SELFTEST PASS");
        0
    } else {
        println!("SELFTEST FAIL");
        1
    }
}

fn cmd_pipeline(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("用法：--pipeline <音频路径> [工作目录名] [--reuse-asr] [--reuse-decode]");
        return 2;
    }
    let audio = Path::new(&args[0]);
    let name = args
        .get(1)
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .unwrap_or_else(|| {
            audio
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "未命名会议".into())
        });
    let cfg = Config::load();
    let ws = pipeline::Workspace::new(&cfg.data_root_path(), &name);
    ws.ensure().expect("创建工作目录失败");
    let ext = audio
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "m4a".into());
    let dest = ws.root.join(format!("原始录音.{ext}"));
    if let Err(e) = std::fs::copy(audio, &dest) {
        eprintln!("复制音频失败：{e}");
        return 1;
    }
    let opts = pipeline::PipelineOptions {
        reuse_asr: args.iter().any(|a| a == "--reuse-asr"),
        reuse_decode: args.iter().any(|a| a == "--reuse-decode"),
    };
    let mut last = String::new();
    match pipeline::run(&cfg, &ws, &opts, &mut |msg| {
        if msg != last {
            println!("{msg}");
            last = msg.to_string();
        }
    }) {
        Ok(r) => {
            println!(
                "PIPELINE OK：目录 {}，语音段 {}，说话人 {}，时长 {:.1} 分钟，成稿 {}",
                r.workspace.display(),
                r.segments,
                r.speakers,
                r.duration_secs / 60.0,
                r.md_path.display()
            );
            0
        }
        Err(e) => {
            eprintln!("PIPELINE FAIL：{e}");
            1
        }
    }
}

fn cmd_simulate_realtime(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("用法：--simulate-realtime <16k单声道f32.pcm> [工作目录名] [--limit <秒>]");
        return 2;
    }
    let pcm_path = Path::new(&args[0]);
    let name = args
        .get(1)
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .unwrap_or_else(|| "实时模拟".into());
    let limit: Option<f64> = args
        .iter()
        .position(|a| a == "--limit")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok());
    let bytes = match std::fs::read(pcm_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("读取 PCM 失败: {e}");
            return 1;
        }
    };
    let mut pcm: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if let Some(l) = limit {
        let n = ((l * 16000.0) as usize).min(pcm.len());
        pcm.truncate(n);
    }
    let cfg = Config::load();
    let ws = pipeline::Workspace::new(&cfg.data_root_path(), &name);
    if let Err(e) = ws.ensure() {
        eprintln!("创建工作目录失败: {e}");
        return 1;
    }
    let _ = std::fs::copy(pcm_path, ws.pcm_path());
    let terms = glossary::load(&cfg.glossary_path());
    let keyterms = glossary::keyterms(&terms);
    let mut session = realtime::RealtimeSession::start(
        cfg.clone(),
        ws.clone(),
        keyterms,
        realtime::SegmenterConfig::default(),
    );
    let state = session.state();
    // 模拟采集回调：每 1024 采样（64 ms）喂一块，不做实时等待
    for chunk in pcm.chunks(1024) {
        session.push(chunk);
    }
    let report = session.finish();
    let st = state.lock().unwrap().clone();
    println!(
        "SIMULATE：切出 {} 批，完成 {} 批，失败 {} 批，词 {} 个，增量段 {} 条，时长 {:.1} 分钟",
        st.batches_cut,
        st.batches_done,
        report.failed,
        report.words.len(),
        st.segments.len(),
        report.duration_secs / 60.0
    );
    if let Some(err) = &report.error {
        eprintln!("上传错误：{err}");
    }
    {
        let mut out = String::new();
        for s in &st.segments {
            out.push_str(&format!(
                "[{:>6.1}] {}：{}{}\n",
                s.start,
                s.speaker,
                s.text,
                if s.pending { "（待确认）" } else { "" }
            ));
        }
        let _ = std::fs::write(ws.root.join("实时发言流.txt"), out);
    }
    if report.words.is_empty() {
        eprintln!("没有词级结果，跳过收尾复查");
        return 1;
    }
    let mut last = String::new();
    match pipeline::finalize_from_words(&cfg, &ws, &report.words, report.duration_secs, &mut |msg| {
        if msg != last {
            println!("{msg}");
            last = msg.to_string();
        }
    }) {
        Ok(r) => {
            println!(
                "实时模拟 + 收尾复查 OK：{} 段，{} 位说话人，成稿 {}",
                r.segments,
                r.speakers,
                r.md_path.display()
            );
            0
        }
        Err(e) => {
            eprintln!("收尾复查失败：{e}");
            1
        }
    }
}

fn cmd_rename_speaker(args: &[String]) -> i32 {
    if args.len() < 3 {
        eprintln!("用法：--rename-speaker <会议目录名> <旧说话人名> <新说话人名>");
        return 2;
    }
    let cfg = Config::load();
    let ws = pipeline::Workspace::new(&cfg.data_root_path(), &args[0]);
    match pipeline::rename_speaker_in_meeting(&cfg, &ws, &args[1], &args[2]) {
        Ok(n) => {
            println!(
                "已改名：{} → {}（本场 {} 段，成稿与说话人档案已同步）",
                args[1], args[2], n
            );
            0
        }
        Err(e) => {
            eprintln!("改名失败：{e}");
            1
        }
    }
}

fn cmd_check() -> i32 {
    let cfg = Config::load();
    let mut ok = true;
    match asr::check_auth(&cfg) {
        Ok(m) => println!("语音识别：{m}"),
        Err(e) => {
            println!("语音识别失败：{e}");
            ok = false;
        }
    }
    match revise::check_llm(&cfg) {
        Ok(m) => println!("文本处理：{m}"),
        Err(e) => {
            println!("文本处理失败：{e}");
            ok = false;
        }
    }
    if ok { 0 } else { 1 }
}
