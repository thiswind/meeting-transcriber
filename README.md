# Meeting Transcriber · 会议录音智能转写

<p align="center">
  <img src="assets/icon-1024.png" alt="Meeting Transcriber 应用图标" width="160">
</p>

macOS 原生桌面会议转写工具：实时录音出初稿，录完后分清说话人、转成文字，结合上下文做保真修正，生成按说话人分段的会议记录。应用本体用 Rust 编写，界面基于 AppKit；语音识别与文本处理调用云端 API，本机只运行一个约 27 MiB 的 CAM++ 说话人嵌入模型，用于跨会议说话人识别与声纹档案库。

![主界面 · 浅色](screenshots/main-light.png)

![主界面 · 深色](screenshots/main-dark.png)

## 功能

- **实时录音转写**：内置麦克风采集（16 kHz 单声道），声学切段后逐批上传识别，发言增量上屏；支持录音中随时修改说话人名称。
- **导入音频处理**：支持导入 `m4a`、`mp4`、`mov`、`m4v`、`wav`、`mp3`、`aiff`、`aif`、`caf`、`aac`、`flac` 等格式（含 AudioToolbox 不支持的容器时自动回退 AVFoundation 解码）。
- **说话人识别与改名**：结合 CAM++ 声纹嵌入做跨会议说话人关联；录音中、录音后与历史会议均可修改说话人显示名称，并同步到终稿语音段、会议记录、实时发言流与说话人档案库。
- **成稿与上下文复查**：语音识别完成后经大模型做上下文保真修正（不改事实、不改口径），生成包含概要、待办与说话人分段逐字稿的 `会议记录.md`。
- **归档管理**：录音与导入先在工作区暂存，成稿后按 `YYYY-MM-DD-事由` 自动归档；支持最近会议切换、打开目录与导出。
- **跟随系统深浅色**：界面实时跟随 macOS 浅色 / 深色外观切换。
- **设置项**：语音识别与文本处理服务地址、密钥、模型可配置；代理可选（默认直连）；数据根目录可配置。

## 构建与运行

要求：macOS 13 及以上（Apple Silicon）、Xcode Command Line Tools、Rust 工具链。

```bash
cargo build --release
bash scripts/build-app.sh
open "dist/Meeting Transcriber.app"
```

## 配置

应用首次启动使用内置默认值，可在「设置」中修改并保存到 `~/Library/Application Support/MeetingTranscriber/config.json`：

| 配置项 | 默认值 |
|---|---|
| 语音识别 Base URL | `https://apinexus.pro/v1` |
| 语音识别模型 | `scribe_v3` |
| 文本处理 Base URL | `https://api.deepseek.com` |
| 文本处理模型 | `deepseek-flash` |
| 代理 | 默认关闭（直连），按需在设置中启用并填写代理地址 |
| 会议数据目录 | `~/Documents/会议录音` |

API 密钥不随仓库分发。可在设置页填写，或在编译期通过本机环境变量注入默认值（`build.rs` 读取 `~/.env` 中的 `APINEX_API_KEY`、`DEEPSEEK_API_KEY` 等，生成的默认值只写入二进制，不进仓库）。运行时也支持环境变量 `MEETING_TRANSCRIBER_PROXY`、`MEETING_TRANSCRIBER_DATA_ROOT` 覆盖。

## 数据与目录

- 每场会议归档为 `数据目录/YYYY-MM-DD-事由/`：包含 `会议记录.md`、`原始录音.<ext>`（或 `原始录音.m4a`）与 `中间文件/`（解码 PCM、语音段、声纹嵌入等）。
- 术语表与说话人档案库保存在 `~/Library/Application Support/MeetingTranscriber/`。
- 音频与文本会发送到所配置的语音识别与文本处理服务，请自行评估数据合规。

## 许可

本项目采用 [PolyForm Noncommercial License 1.0.0](LICENSE) 授权：仅允许非商业用途，禁止商业使用。商业授权请联系作者。

## 第三方组件

- 说话人嵌入模型 `assets/campplus.onnx`（CAM++，来自 3D-Speaker / ModelScope 生态，遵循其原始许可）。
- Rust 依赖见 `Cargo.toml` 与 `Cargo.lock`。
