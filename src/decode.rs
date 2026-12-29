//! 音频解码：任意 m4a/wav 输入 → 16 kHz 单声道 f32 PCM（ExtAudioFile 负责解码与重采样）。
//! 流式：按 10 秒块回调，不把整段音频一次性放入内存（E-08）。
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsPacked, kAudioFormatFlagsNativeEndian, kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFURL, CFURLPathStyle, CFRetained, CFString};
use std::path::Path;

pub const DECODE_RATE: usize = 16000;
const CHUNK_FRAMES: usize = 16000 * 10;

/// 流式解码：每块 16 kHz 单声道 f32 交给回调，返回总采样数。
pub fn decode_stream(path: &Path, on_chunk: &mut dyn FnMut(&[f32])) -> Result<usize, String> {
    let path_str = path.to_string_lossy().to_string();
    let cf_path = CFString::from_str(&path_str);
    let cf_url: CFRetained<CFURL> = CFURL::with_file_system_path(
        None,
        Some(&cf_path),
        CFURLPathStyle::CFURLPOSIXPathStyle,
        false,
    )
    .ok_or_else(|| format!("无法构造文件 URL：{path_str}"))?;

    let mut file_ref: objc2_audio_toolbox::ExtAudioFileRef = std::ptr::null_mut();
    let mut out_ptr = std::ptr::NonNull::new(&mut file_ref as *mut _).unwrap();
    let status = unsafe { objc2_audio_toolbox::ExtAudioFileOpenURL(&cf_url, out_ptr) };
    if status != 0 || file_ref.is_null() {
        return decode_via_avfoundation(path, on_chunk).map_err(|e| {
            format!("打开音频文件失败（OSStatus {status}）：{path_str}；AVFoundation 回退失败：{e}")
        });
    }

    let mut client = AudioStreamBasicDescription {
        mSampleRate: DECODE_RATE as f64,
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
    let status = unsafe {
        objc2_audio_toolbox::ExtAudioFileSetProperty(
            file_ref,
            objc2_audio_toolbox::kExtAudioFileProperty_ClientDataFormat,
            std::mem::size_of::<AudioStreamBasicDescription>() as u32,
            std::ptr::NonNull::new(&mut client as *mut _ as *mut core::ffi::c_void).unwrap(),
        )
    };
    if status != 0 {
        unsafe { objc2_audio_toolbox::ExtAudioFileDispose(file_ref) };
        // 部分容器/编码（如飞书导出的 Opus-in-MP4、含视频轨的 mp4/mov）AudioToolbox 打不开，回退 AVFoundation。
        return decode_via_avfoundation(path, on_chunk)
            .map_err(|e| format!("设置解码输出格式失败（OSStatus {status}）；AVFoundation 回退失败：{e}"));
    }

    let mut total = 0usize;
    let mut scratch: Vec<f32> = vec![0.0; CHUNK_FRAMES];
    loop {
        let mut frames: u32 = CHUNK_FRAMES as u32;
        let mut abl = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 1,
                mDataByteSize: (CHUNK_FRAMES * 4) as u32,
                mData: scratch.as_mut_ptr() as *mut core::ffi::c_void,
            }],
        };
        let mut abl_ptr = std::ptr::NonNull::new(&mut abl).unwrap();
        let status = unsafe {
            objc2_audio_toolbox::ExtAudioFileRead(
                file_ref,
                std::ptr::NonNull::new(&mut frames).unwrap(),
                abl_ptr,
            )
        };
        if status != 0 {
            unsafe { objc2_audio_toolbox::ExtAudioFileDispose(file_ref) };
            return Err(format!("解码失败（OSStatus {status}）"));
        }
        if frames == 0 {
            break;
        }
        let n = frames as usize;
        on_chunk(&scratch[..n]);
        total += n;
    }
    unsafe { objc2_audio_toolbox::ExtAudioFileDispose(file_ref) };
    Ok(total)
}

fn set_dict_number(
    dict: &objc2_foundation::NSMutableDictionary<objc2_foundation::NSString, objc2::runtime::AnyObject>,
    key: Option<&'static objc2_foundation::NSString>,
    value: objc2::rc::Retained<objc2_foundation::NSNumber>,
) {
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2_foundation::NSCopying;
    let Some(key) = key else {
        return;
    };
    let key_obj: &ProtocolObject<dyn NSCopying> = ProtocolObject::from_ref(key);
    let val_obj: &AnyObject = unsafe { &*(&*value as *const _ as *const AnyObject) };
    unsafe { dict.setObject_forKey(val_obj, key_obj) };
}

/// AVFoundation 回退解码：输出 16 kHz 单声道 Float32 PCM。
/// 覆盖 AudioToolbox 不支持的情形（Opus-in-MP4、带视频轨的 mp4/mov 等）。
fn decode_via_avfoundation(path: &Path, on_chunk: &mut dyn FnMut(&[f32])) -> Result<usize, String> {
    use objc2::runtime::AnyObject;
    use objc2::AllocAnyThread;
    use objc2_av_foundation::{
        AVAsset, AVAssetReader, AVAssetReaderOutput, AVAssetReaderStatus,
        AVAssetReaderTrackOutput, AVMediaTypeAudio,
    };
    use objc2_avf_audio::{
        AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsBigEndianKey, AVLinearPCMIsFloatKey,
        AVLinearPCMIsNonInterleaved, AVNumberOfChannelsKey, AVSampleRateKey,
    };
    use objc2_core_media::CMSampleBufferGetDataBuffer;
    use objc2_foundation::{NSMutableDictionary, NSNumber, NSString, NSURL};

    let path_str = path.to_string_lossy();
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path_str));
    let asset = unsafe { AVAsset::assetWithURL(&url) };
    let Some(audio_type) = (unsafe { AVMediaTypeAudio }) else {
        return Err("缺少音频类型常量".into());
    };
    let tracks = unsafe { asset.tracksWithMediaType(audio_type) };
    let Some(track) = tracks.firstObject() else {
        return Err("文件中没有音轨".into());
    };

    let dict = NSMutableDictionary::<NSString, AnyObject>::new();
    set_dict_number(
        &dict,
        unsafe { AVFormatIDKey },
        NSNumber::numberWithUnsignedInt(kAudioFormatLinearPCM as u32),
    );
    set_dict_number(
        &dict,
        unsafe { AVSampleRateKey },
        NSNumber::numberWithDouble(DECODE_RATE as f64),
    );
    set_dict_number(
        &dict,
        unsafe { AVNumberOfChannelsKey },
        NSNumber::numberWithUnsignedInt(1),
    );
    set_dict_number(
        &dict,
        unsafe { AVLinearPCMBitDepthKey },
        NSNumber::numberWithUnsignedInt(32),
    );
    set_dict_number(
        &dict,
        unsafe { AVLinearPCMIsFloatKey },
        NSNumber::numberWithBool(true),
    );
    set_dict_number(
        &dict,
        unsafe { AVLinearPCMIsBigEndianKey },
        NSNumber::numberWithBool(false),
    );
    set_dict_number(
        &dict,
        unsafe { AVLinearPCMIsNonInterleaved },
        NSNumber::numberWithBool(false),
    );

    let output = unsafe {
        AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
            &track,
            Some(&dict),
        )
    };
    let reader = match unsafe { AVAssetReader::initWithAsset_error(AVAssetReader::alloc(), &asset) }
    {
        Ok(r) => r,
        Err(e) => return Err(format!("创建 AVAssetReader 失败：{e}")),
    };
    let output_base: &AVAssetReaderOutput =
        unsafe { &*(&*output as *const AVAssetReaderTrackOutput as *const AVAssetReaderOutput) };
    unsafe { reader.addOutput(output_base) };
    if !unsafe { reader.startReading() } {
        let err = unsafe { reader.error() }
            .map(|e| e.to_string())
            .unwrap_or_else(|| "未知错误".into());
        return Err(format!("启动解码失败：{err}"));
    }

    let mut total = 0usize;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let sample: Option<objc2::rc::Retained<objc2_core_media::CMSampleBuffer>> =
            unsafe { objc2::msg_send![&*output, copyNextSampleBuffer] };
        let Some(sample) = sample else {
            break;
        };
        let Some(block) = (unsafe { CMSampleBufferGetDataBuffer(&sample) }) else {
            continue;
        };
        let len = unsafe { block.data_length() };
        if len < 4 {
            continue;
        }
        let byte_len = len - len % 4;
        buf.resize(byte_len, 0);
        let Some(dst) =
            std::ptr::NonNull::new(buf.as_mut_ptr() as *mut std::ffi::c_void)
        else {
            continue;
        };
        let st = unsafe { block.copy_data_bytes(0, byte_len, dst) };
        if st != 0 {
            return Err(format!("读取解码数据失败（OSStatus {st}）"));
        }
        let mut samples = Vec::with_capacity(byte_len / 4);
        for c in buf[..byte_len].chunks_exact(4) {
            samples.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        }
        on_chunk(&samples);
        total += samples.len();
    }
    let status = unsafe { reader.status() };
    if status != AVAssetReaderStatus::Completed {
        let err = unsafe { reader.error() }
            .map(|e| e.to_string())
            .unwrap_or_else(|| "未知错误".into());
        return Err(format!("解码未完成（status {}）：{err}", status.0));
    }
    Ok(total)
}

/// 解码到内存（用于短片段、自测与嵌入切片）。
pub fn decode_to_16k_mono(path: &Path) -> Result<Vec<f32>, String> {
    let mut pcm = Vec::new();
    decode_stream(path, &mut |chunk| pcm.extend_from_slice(chunk))?;
    Ok(pcm)
}

/// 从已落盘的 f32 PCM 原始文件读取 `[start_sec, end_sec)` 区间。
pub fn read_pcm_slice(
    raw_path: &Path,
    start_sec: f64,
    end_sec: f64,
) -> Result<Vec<f32>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(raw_path).map_err(|e| format!("打开 PCM 文件失败: {e}"))?;
    let len = f.metadata().map(|m| m.len() as usize).unwrap_or(0);
    let total = len / 4;
    let a = ((start_sec * DECODE_RATE as f64).floor() as isize).max(0) as usize;
    let b = (((end_sec * DECODE_RATE as f64).ceil() as usize).min(total)).max(a);
    if b <= a {
        return Ok(vec![]);
    }
    f.seek(SeekFrom::Start((a * 4) as u64))
        .map_err(|e| format!("定位失败: {e}"))?;
    let mut buf = vec![0u8; (b - a) * 4];
    f.read_exact(&mut buf).map_err(|e| format!("读取失败: {e}"))?;
    let mut out = Vec::with_capacity(b - a);
    for c in buf.chunks_exact(4) {
        out.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
    }
    Ok(out)
}

/// 把一块 f32 PCM 追加写入原始文件。
pub fn append_pcm(raw_path: &Path, chunk: &[f32]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(raw_path)?;
    let mut bytes = Vec::with_capacity(chunk.len() * 4);
    for v in chunk {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    f.write_all(&bytes)
}
