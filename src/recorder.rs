//! 录音器：AVAudioEngine 采集内置麦克风 → 重采样为 16 kHz 单声道 f32。
//! 采集线程只做格式转换与转发；落盘（`原始录音.m4a` AAC-LC 16 kHz 48 kbps、`中间文件/00-16k单声道.pcm`）
//! 与实时切段/上传（`RealtimeSession::push`）都在独立的 pump 线程完成。
//! 录音期间持有电源断言（只防空闲休眠，E-12）；锁定内置麦克风；权限状态由 `poll_permission` 供界面轮询。
use crate::config::Config;
use crate::pipeline::Workspace;
use crate::realtime::{RealtimeSession, RealtimeState, SegmenterConfig};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_app_kit::NSApplication;
use objc2_audio_toolbox::{
    kAudioFileM4AType, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global,
    kExtAudioFileProperty_AudioConverter, kExtAudioFileProperty_ClientDataFormat,
    AudioConverterSetProperty, AudioUnitSetProperty, ExtAudioFileCreateWithURL, ExtAudioFileDispose,
    ExtAudioFileRef, ExtAudioFileSetProperty, ExtAudioFileWrite, kAudioConverterEncodeBitRate,
};
use objc2_avf_audio::{
    AVAudioApplication, AVAudioApplicationRecordPermission, AVAudioBuffer, AVAudioCommonFormat,
    AVAudioConverter, AVAudioConverterInputStatus, AVAudioEngine, AVAudioFormat, AVAudioInputNode,
    AVAudioPCMBuffer, AVAudioTime,
};
use objc2_core_audio::{
    kAudioDevicePropertyStreams, kAudioDevicePropertyTransportType, kAudioDeviceTransportTypeBuiltIn,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeInput, kAudioObjectSystemObject, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectPropertyAddress,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatFlagsNativeEndian,
    kAudioFormatLinearPCM, kAudioFormatMPEG4AAC, AudioBuffer, AudioBufferList,
    AudioStreamBasicDescription, MPEG4ObjectID,
};
use objc2_core_foundation::{CFString, CFURL, CFURLPathStyle};
use objc2_foundation::{NSProcessInfo, NSString, NSActivityOptions};
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI8, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// 录音输出采样率与声道（线下单声道，见设计方案 §2）
pub const REC_RATE: f64 = 16_000.0;
/// 原始 m4a 码率（AAC-LC 16 kHz 单声道 48 kbps）
const AAC_BITRATE: u32 = 48_000;

// ---------------- 麦克风权限 ----------------

static PERM: AtomicI8 = AtomicI8::new(0); // 0 = 未决/请求中，1 = 已授权，-1 = 已拒绝

/// 当前麦克风权限：0 未决，1 已授权，-1 已拒绝。第一次调用会同步系统当前状态。
pub fn poll_permission() -> i8 {
    let cur = unsafe { AVAudioApplication::sharedInstance().recordPermission() };
    if cur == AVAudioApplicationRecordPermission::Granted {
        PERM.store(1, Ordering::SeqCst);
        1
    } else if cur == AVAudioApplicationRecordPermission::Denied {
        PERM.store(-1, Ordering::SeqCst);
        -1
    } else {
        PERM.load(Ordering::SeqCst)
    }
}

/// 请求麦克风权限（系统弹窗）。结果通过 `poll_permission` 轮询。
pub fn request_permission() {
    if PERM.load(Ordering::SeqCst) != 0 {
        return;
    }
    let block = RcBlock::new(|granted: objc2::runtime::Bool| {
        PERM.store(if granted.as_bool() { 1 } else { -1 }, Ordering::SeqCst);
    });
    unsafe {
        AVAudioApplication::requestRecordPermissionWithCompletionHandler(&*RcBlock::as_ptr(&block));
    }
}

/// 打开系统设置的「麦克风」隐私面板（权限被拒时的恢复路径）。
pub fn open_mic_settings() {
    if let Some(url) = objc2_foundation::NSURL::URLWithString(&NSString::from_str(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
    )) {
        unsafe {
            objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url);
        }
    }
}

// ---------------- 内置麦克风锁定 ----------------

fn addr(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn get_u32_prop(id: u32, selector: u32, scope: u32) -> Option<u32> {
    let a = addr(selector, scope);
    let mut size = 4u32;
    let mut val = 0u32;
    let st = unsafe {
        AudioObjectGetPropertyData(
            id,
            NonNull::from(&a),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(&mut val as *mut u32 as *mut c_void).unwrap(),
        )
    };
    if st == 0 {
        Some(val)
    } else {
        None
    }
}

/// 返回第一个内置输入设备（MacBook 内置麦克风）的 AudioDeviceID。
fn builtin_input_device() -> Option<u32> {
    let a = addr(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
    let mut size = 0u32;
    let st = unsafe {
        AudioObjectGetPropertyDataSize(
            kAudioObjectSystemObject as u32,
            NonNull::from(&a),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    if st != 0 || size == 0 {
        return None;
    }
    let n = (size as usize) / 4;
    let mut ids = vec![0u32; n];
    let mut io = size;
    let st = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as u32,
            NonNull::from(&a),
            0,
            std::ptr::null(),
            NonNull::from(&mut io),
            NonNull::new(ids.as_mut_ptr() as *mut c_void).unwrap(),
        )
    };
    if st != 0 {
        return None;
    }
    for id in ids {
        let transport = get_u32_prop(id, kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal)?;
        if transport != kAudioDeviceTransportTypeBuiltIn {
            continue;
        }
        // 输入流数 > 0 才是带麦克风的设备
        let sa = addr(kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput);
        let mut ssize = 0u32;
        let st = unsafe {
            AudioObjectGetPropertyDataSize(
                id,
                NonNull::from(&sa),
                0,
                std::ptr::null(),
                NonNull::from(&mut ssize),
            )
        };
        if st == 0 && ssize > 0 {
            return Some(id);
        }
    }
    None
}

// ---------------- 16 kHz 采集转换（tap 内） ----------------

/// tap 回调线程私有的转换状态：输入格式变化时重建转换器。
struct TapCtx {
    src_rate: f64,
    converter: Option<Retained<AVAudioConverter>>,
    dst: Option<Retained<AVAudioFormat>>,
}

impl TapCtx {
    fn new() -> Self {
        TapCtx {
            src_rate: 0.0,
            converter: None,
            dst: None,
        }
    }

    /// 把 tap 交来的 PCM 缓冲转成 16 kHz 单声道 f32。
    fn convert(&mut self, buf: &AVAudioPCMBuffer) -> Option<Vec<f32>> {
        let in_fmt = unsafe { buf.format() };
        let rate = unsafe { in_fmt.sampleRate() };
        if rate <= 0.0 {
            return None;
        }
        let need_rebuild = self.converter.is_none() || (rate - self.src_rate).abs() > 1.0;
        if need_rebuild {
            let dst = unsafe {
                AVAudioFormat::initStandardFormatWithSampleRate_channels(
                    AVAudioFormat::alloc(),
                    REC_RATE,
                    1,
                )
            }?;
            let conv = unsafe {
                AVAudioConverter::initFromFormat_toFormat(AVAudioConverter::alloc(), &in_fmt, &dst)
            }?;
            self.converter = Some(conv);
            self.dst = Some(dst);
            self.src_rate = rate;
        }
        let conv = self.converter.as_ref()?;
        let dst_fmt = self.dst.as_ref()?;
        let frames = unsafe { buf.frameLength() } as usize;
        if frames == 0 {
            return None;
        }
        let ratio = REC_RATE / rate;
        let cap = (((frames as f64) * ratio).ceil() as u32).max(256) + 64;
        let out = unsafe {
            AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), dst_fmt, cap)
        }?;
        let consumed = std::cell::Cell::new(false);
        let in_ptr = buf as *const AVAudioPCMBuffer as *mut AVAudioBuffer;
        let block = RcBlock::new(
            move |_packets: u32, status: NonNull<AVAudioConverterInputStatus>| -> *mut AVAudioBuffer {
                unsafe {
                    if consumed.replace(true) {
                        status.as_ptr().write(AVAudioConverterInputStatus::NoDataNow);
                        std::ptr::null_mut()
                    } else {
                        status.as_ptr().write(AVAudioConverterInputStatus::HaveData);
                        in_ptr
                    }
                }
            },
        );
        let mut err: Option<Retained<objc2_foundation::NSError>> = None;
        let _st = unsafe {
            conv.convertToBuffer_error_withInputFromBlock(&out, Some(&mut err), RcBlock::as_ptr(&block))
        };
        let n = unsafe { out.frameLength() } as usize;
        if n == 0 {
            return None;
        }
        let ptr = unsafe { out.floatChannelData() };
        if ptr.is_null() {
            return None;
        }
        let ch0 = unsafe { (*ptr).as_ptr() };
        let samples = unsafe { std::slice::from_raw_parts(ch0, n) };
        Some(samples.to_vec())
    }
}

// ---------------- m4a 写入句柄 ----------------

struct ExtFile(ExtAudioFileRef);
unsafe impl Send for ExtFile {}

impl ExtFile {
    fn create(path: &std::path::Path) -> Result<Self, String> {
        let path_str = path.to_string_lossy().to_string();
        let cf_path = CFString::from_str(&path_str);
        let url: objc2_core_foundation::CFRetained<CFURL> = CFURL::with_file_system_path(
            None,
            Some(&cf_path),
            CFURLPathStyle::CFURLPOSIXPathStyle,
            false,
        )
        .ok_or_else(|| format!("无法构造文件 URL：{path_str}"))?;
        let mut file_desc = AudioStreamBasicDescription {
            mSampleRate: REC_RATE,
            mFormatID: kAudioFormatMPEG4AAC,
            mFormatFlags: MPEG4ObjectID::AAC_LC.0 as u32,
            mBytesPerPacket: 0,
            mFramesPerPacket: 1024,
            mBytesPerFrame: 0,
            mChannelsPerFrame: 1,
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        let mut fref: ExtAudioFileRef = std::ptr::null_mut();
        let st = unsafe {
            ExtAudioFileCreateWithURL(
                &url,
                kAudioFileM4AType,
                NonNull::from(&mut file_desc),
                std::ptr::null(),
                objc2_audio_toolbox::AudioFileFlags::EraseFile.0,
                NonNull::from(&mut fref),
            )
        };
        if st != 0 || fref.is_null() {
            return Err(format!("创建 m4a 失败（OSStatus {st}）：{path_str}"));
        }
        // 客户端数据格式：16 kHz 单声道 float32 PCM
        let mut client = AudioStreamBasicDescription {
            mSampleRate: REC_RATE,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagsNativeEndian
                | kAudioFormatFlagIsFloat
                | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 4,
            mFramesPerPacket: 1,
            mBytesPerFrame: 4,
            mChannelsPerFrame: 1,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let st = unsafe {
            ExtAudioFileSetProperty(
                fref,
                kExtAudioFileProperty_ClientDataFormat,
                std::mem::size_of::<AudioStreamBasicDescription>() as u32,
                NonNull::new(&mut client as *mut _ as *mut c_void).unwrap(),
            )
        };
        if st != 0 {
            unsafe { ExtAudioFileDispose(fref) };
            return Err(format!("设置 m4a 客户端格式失败（OSStatus {st}）"));
        }
        // 取出内部 AudioConverter 设置码率 48 kbps 再写回
        let mut conv: objc2_audio_toolbox::AudioConverterRef = std::ptr::null_mut();
        let mut csize = std::mem::size_of::<objc2_audio_toolbox::AudioConverterRef>() as u32;
        let st = unsafe {
            objc2_audio_toolbox::ExtAudioFileGetProperty(
                fref,
                kExtAudioFileProperty_AudioConverter,
                NonNull::from(&mut csize),
                NonNull::new(&mut conv as *mut _ as *mut c_void).unwrap(),
            )
        };
        if st == 0 && !conv.is_null() {
            let mut bitrate = AAC_BITRATE;
            unsafe {
                AudioConverterSetProperty(
                    conv,
                    kAudioConverterEncodeBitRate,
                    4,
                    NonNull::new(&mut bitrate as *mut u32 as *mut c_void).unwrap(),
                );
                ExtAudioFileSetProperty(
                    fref,
                    kExtAudioFileProperty_AudioConverter,
                    csize,
                    NonNull::new(&mut conv as *mut _ as *mut c_void).unwrap(),
                );
            }
        }
        Ok(ExtFile(fref))
    }

    fn write(&self, pcm: &[f32]) -> Result<(), String> {
        if pcm.is_empty() {
            return Ok(());
        }
        let mut abl = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 1,
                mDataByteSize: (pcm.len() * 4) as u32,
                mData: pcm.as_ptr() as *mut c_void,
            }],
        };
        let st = unsafe {
            ExtAudioFileWrite(self.0, pcm.len() as u32, NonNull::from(&mut abl))
        };
        if st != 0 {
            return Err(format!("写入 m4a 失败（OSStatus {st}）"));
        }
        Ok(())
    }

    fn close(self) {
        unsafe { ExtAudioFileDispose(self.0) };
    }
}

// ---------------- pump 线程 ----------------

struct Pump {
    session: RealtimeSession,
    ext: ExtFile,
    pcm_path: PathBuf,
    level: Arc<Mutex<f32>>,
    errors: Arc<Mutex<Vec<String>>>,
    samples: Arc<Mutex<usize>>,
    last_level_ms: u128,
    t0: std::time::Instant,
}

impl Pump {
    fn run(
        mut self,
        rx: Receiver<Vec<f32>>,
        done_tx: Sender<RealtimeSession>,
    ) {
        use std::io::Write;
        let mut pcm_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.pcm_path);
        while let Ok(chunk) = rx.recv() {
            if chunk.is_empty() {
                continue;
            }
            self.session.push(&chunk);
            if let Ok(f) = pcm_file.as_mut() {
                let mut bytes = Vec::with_capacity(chunk.len() * 4);
                for v in &chunk {
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
                if let Err(e) = f.write_all(&bytes) {
                    self.errors.lock().map(|mut v| v.push(format!("写 PCM 失败：{e}"))).ok();
                }
            }
            if let Err(e) = self.ext.write(&chunk) {
                let mut errs = self.errors.lock().unwrap();
                if errs.last().map(|s| s != &e).unwrap_or(true) {
                    errs.push(e);
                }
            }
            if let Ok(mut n) = self.samples.lock() {
                *n += chunk.len();
            }
            // 电平：每 100 ms 更新一次（≤10 Hz）
            let now = self.t0.elapsed().as_millis();
            if now.saturating_sub(self.last_level_ms) >= 100 {
                let rms = (chunk.iter().map(|x| x * x).sum::<f32>() / chunk.len() as f32).sqrt();
                if let Ok(mut l) = self.level.lock() {
                    let v = rms.min(1.0);
                    *l = *l * 0.5 + v * 0.5;
                }
                self.last_level_ms = now;
            }
        }
        self.ext.close();
        let _ = done_tx.send(self.session);
    }
}

// ---------------- Recorder ----------------

pub struct Recorder {
    engine: Retained<AVAudioEngine>,
    input: Retained<AVAudioInputNode>,
    /// tap 闭包持有 Sender 克隆；停止时必须先释放它，否则落盘线程的 rx.recv() 永不返回。
    tap: Option<RcBlock<dyn Fn(NonNull<AVAudioPCMBuffer>, NonNull<AVAudioTime>)>>,
    tx: Option<Sender<Vec<f32>>>,
    pump: Option<JoinHandle<()>>,
    done_rx: Option<Receiver<RealtimeSession>>,
    activity: Option<Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>>,
    level: Arc<Mutex<f32>>,
    errors: Arc<Mutex<Vec<String>>>,
    samples: Arc<Mutex<usize>>,
    state: Arc<Mutex<RealtimeState>>,
    running: bool,
    mic_locked: bool,
}

impl Recorder {
    /// 启动录音（必须在主线程调用）。返回的 `Recorder` 持有 AVAudioEngine，不能跨线程移动。
    pub fn start(cfg: Config, ws: Workspace, keyterms: Vec<String>) -> Result<Recorder, String> {
        let _mtm = unsafe { objc2::MainThreadMarker::new_unchecked() };
        let _ = unsafe { NSApplication::sharedApplication(_mtm) };
        ws.ensure().map_err(|e| format!("创建工作目录失败：{e}"))?;
        // 新工作目录：旧 PCM 不保留（本次录音另起一份），旧 m4a 覆盖
        let pcm_path = ws.pcm_path();
        let _ = std::fs::write(&pcm_path, b"");
        let m4a_path = ws.audio_path();
        let ext = ExtFile::create(&m4a_path)?;

        let session = RealtimeSession::start(cfg, ws, keyterms, SegmenterConfig::default());
        let state = session.state();
        let level = Arc::new(Mutex::new(0.0f32));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let samples = Arc::new(Mutex::new(0usize));

        let (tx, rx) = channel::<Vec<f32>>();
        let (done_tx, done_rx) = channel::<RealtimeSession>();
        let pump = Pump {
            session,
            ext,
            pcm_path,
            level: level.clone(),
            errors: errors.clone(),
            samples: samples.clone(),
            last_level_ms: 0,
            t0: std::time::Instant::now(),
        };
        let pump_handle = std::thread::Builder::new()
            .name("recorder-pump".into())
            .spawn(move || pump.run(rx, done_tx))
            .map_err(|e| format!("启动落盘线程失败：{e}"))?;

        // ---- AVAudioEngine 配置 ----
        let engine = unsafe { AVAudioEngine::init(AVAudioEngine::alloc()) };
        let input = unsafe { engine.inputNode() };
        // 锁定内置麦克风
        let mut mic_locked = false;
        if let Some(dev) = builtin_input_device() {
            let au = unsafe { input.audioUnit() };
            let st = unsafe {
                AudioUnitSetProperty(
                    au,
                    kAudioOutputUnitProperty_CurrentDevice,
                    kAudioUnitScope_Global,
                    0,
                    &dev as *const u32 as *const c_void,
                    std::mem::size_of::<u32>() as u32,
                )
            };
            mic_locked = st == 0;
        }

        let ctx = Arc::new(Mutex::new(TapCtx::new()));
        let tx_tap = tx.clone();
        let tap = RcBlock::new(
            move |buf: NonNull<AVAudioPCMBuffer>, _when: NonNull<AVAudioTime>| {
                let buf_ref: &AVAudioPCMBuffer = unsafe { buf.as_ref() };
                let mut guard = match ctx.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                if let Some(chunk) = guard.convert(buf_ref) {
                    let _ = tx_tap.send(chunk);
                }
            },
        );
        unsafe {
            input.installTapOnBus_bufferSize_format_block(
                0,
                4096,
                None,
                RcBlock::as_ptr(&tap),
            );
        }
        unsafe { engine.prepare() };
        if let Err(e) = unsafe { engine.startAndReturnError() } {
            unsafe { input.removeTapOnBus(0) };
            drop(tap);
            drop(tx);
            let _ = pump_handle.join();
            return Err(format!("启动音频引擎失败：{}", e.localizedDescription()));
        }

        // 电源断言：防空闲休眠（不合盖，不合盖特殊处理，E-12）
        let activity = unsafe {
            NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiated | NSActivityOptions::IdleSystemSleepDisabled,
                &NSString::from_str("会议录音进行中，防止空闲休眠"),
            )
        };

        Ok(Recorder {
            engine,
            input,
            tap: Some(tap),
            tx: Some(tx),
            pump: Some(pump_handle),
            done_rx: Some(done_rx),
            activity: Some(activity),
            level,
            errors,
            samples,
            state,
            running: true,
            mic_locked,
        })
    }

    /// 当前输入电平（线性 RMS，0–1，已平滑）。
    pub fn level(&self) -> f32 {
        *self.level.lock().unwrap()
    }

    /// 实时状态（供界面轮询）。
    pub fn state(&self) -> Arc<Mutex<RealtimeState>> {
        self.state.clone()
    }

    /// 已录时长（秒）。
    pub fn duration_secs(&self) -> f64 {
        *self.samples.lock().unwrap() as f64 / REC_RATE
    }

    pub fn mic_locked(&self) -> bool {
        self.mic_locked
    }

    /// 录音期间的落盘/编码错误（若有）。
    pub fn take_errors(&self) -> Vec<String> {
        let mut v = self.errors.lock().unwrap();
        std::mem::take(&mut *v)
    }

    /// 停止录音：撤 tap、停引擎、结束落盘线程，返回实时转写会话（由调用方在后台线程做收尾复查）。
    pub fn stop(&mut self) -> Option<RealtimeSession> {
        if !self.running {
            return None;
        }
        self.running = false;
        unsafe {
            self.input.removeTapOnBus(0);
            self.engine.stop();
        }
        // 关键顺序：先释放 tap（其闭包持有 Sender 克隆），再丢弃主 Sender，
        // 落盘线程的 rx.recv() 才会返回 Err 并退出循环、关闭 m4a、交回会话。
        self.tap.take();
        self.tx.take();
        if let Some(h) = self.pump.take() {
            let _ = h.join();
        }
        if let Some(act) = self.activity.take() {
            unsafe { NSProcessInfo::processInfo().endActivity(&act) };
        }
        if let Ok(mut l) = self.level.lock() {
            *l = 0.0;
        }
        self.done_rx.as_ref().and_then(|rx| rx.recv().ok())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.running {
            unsafe {
                self.input.removeTapOnBus(0);
                self.engine.stop();
            }
            self.running = false;
            self.tap.take();
            self.tx.take();
            if let Some(h) = self.pump.take() {
                let _ = h.join();
            }
            if let Some(act) = self.activity.take() {
                unsafe { NSProcessInfo::processInfo().endActivity(&act) };
            }
        }
        let _ = AVAudioCommonFormat::PCMFormatFloat32;
    }
}
