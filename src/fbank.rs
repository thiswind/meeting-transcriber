//! Kaldi 风格 fbank 特征（CAM++ 说话人嵌入的输入）。
//!
//! 与 Python 参考实现（/tmp/mt-research/calib/probe6.py::kaldi_fbank，snip=False）
//! 逐项对齐：Povey 窗、逐帧去直流、逐帧预加重、镜像反射填边、80 维 mel、
//! 取 ln 后保留 f32、逐 bin 减时间均值（CMN）。与 sherpa-onnx 参考嵌入的余弦 0.99993。
use rustfft::{num_complex::Complex, FftPlanner};

pub const SAMPLE_RATE: usize = 16000;
pub const WIN: usize = 400;
pub const SHIFT: usize = 160;
pub const NFFT: usize = 512;
pub const NUM_MEL: usize = 80;
const LOW_FREQ: f64 = 20.0;
const HIGH_FREQ: f64 = 7600.0; // sr/2 + high(-400)
const PREEMPH: f64 = 0.97;

fn hz_to_mel(x: f64) -> f64 {
    1127.0 * (1.0 + x / 700.0).ln()
}

fn mel_filterbank() -> Vec<Vec<f64>> {
    let ml = hz_to_mel(LOW_FREQ);
    let mh = hz_to_mel(HIGH_FREQ);
    let step = (mh - ml) / (NUM_MEL as f64 + 1.0);
    let bins = NFFT / 2 + 1;
    let mut fb = vec![vec![0.0f64; bins]; NUM_MEL];
    let bin_mels: Vec<f64> = (0..bins)
        .map(|j| hz_to_mel((SAMPLE_RATE as f64 / NFFT as f64) * j as f64))
        .collect();
    for i in 0..NUM_MEL {
        let left = ml + i as f64 * step;
        let center = left + step;
        let right = center + step;
        for j in 0..bins {
            let m = bin_mels[j];
            if m > left && m < right {
                fb[i][j] = if m <= center {
                    (m - left) / (center - left)
                } else {
                    (right - m) / (right - center)
                };
            }
        }
    }
    fb
}

fn povey_window() -> Vec<f64> {
    (0..WIN)
        .map(|n| {
            let c = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / (WIN as f64 - 1.0)).cos();
            c.powf(0.85)
        })
        .collect()
}

/// 计算 fbank，返回 (T, 80) 的扁平 Vec（按帧主序）。
pub fn fbank(x: &[f32]) -> (usize, Vec<f32>) {
    let n = x.len();
    if n == 0 {
        return (0, Vec::new());
    }
    let xs: Vec<f64> = x.iter().map(|&v| v as f64).collect();
    let t_frames = (n as f64 / SHIFT as f64).ceil() as usize;
    let window = povey_window();
    let fb = mel_filterbank();

    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(NFFT);

    let mut out = vec![0.0f32; t_frames * NUM_MEL];
    let mut seg = vec![0.0f64; WIN];
    let mut pre = vec![0.0f64; WIN];
    let mut buf = vec![Complex::<f64>::new(0.0, 0.0); NFFT];
    let mut spec = vec![0.0f64; NFFT / 2 + 1];
    let mut mels = vec![0.0f64; NUM_MEL];

    for t in 0..t_frames {
        let onset = (t * SHIFT) as isize + (SHIFT / 2) as isize - (WIN / 2) as isize;
        for k in 0..WIN {
            let mut idx = onset + k as isize;
            while idx < 0 || idx >= n as isize {
                if idx < 0 {
                    idx = -idx;
                }
                if idx >= n as isize {
                    idx = 2 * n as isize - 2 - idx;
                }
            }
            seg[k] = xs[idx as usize];
        }
        let mean: f64 = seg.iter().sum::<f64>() / WIN as f64;
        for v in seg.iter_mut() {
            *v -= mean;
        }
        pre[0] = seg[0] * (1.0 - PREEMPH);
        for k in 1..WIN {
            pre[k] = seg[k] - PREEMPH * seg[k - 1];
        }
        for k in 0..NFFT {
            let re = if k < WIN { pre[k] * window[k] } else { 0.0 };
            buf[k] = Complex::new(re, 0.0);
        }
        fft.process(&mut buf);
        for (j, s) in spec.iter_mut().enumerate() {
            let c = buf[j];
            *s = c.re * c.re + c.im * c.im;
        }
        for i in 0..NUM_MEL {
            let mut acc = 0.0f64;
            let row = &fb[i];
            for j in 0..spec.len() {
                acc += spec[j] * row[j];
            }
            mels[i] = acc.max(1e-10).ln();
        }
        for i in 0..NUM_MEL {
            out[t * NUM_MEL + i] = mels[i] as f32;
        }
    }

    // 逐 bin 去时间均值（CMN），保持 f32
    for i in 0..NUM_MEL {
        let mut sum = 0.0f64;
        for t in 0..t_frames {
            sum += out[t * NUM_MEL + i] as f64;
        }
        let mean = (sum / t_frames as f64) as f32;
        for t in 0..t_frames {
            out[t * NUM_MEL + i] -= mean;
        }
    }
    (t_frames, out)
}
