//! 图形界面（AppKit，方案 B：单窗工作台 + 菜单栏状态项 + Dock 角标）。
//! V2 视觉：macOS Big Sur–Sonoma 一代活力材质（vibrancy）——磨砂窗口底 + 半透明圆角卡片 +
//! SF 字体 / SF Symbols / 系统语义色；设计定稿见 docs/界面设计-V2-20261229.md。
//! 七状态：空库、录音中、处理中、已完成、失败、权限被拒，外加两个云端态（上传失败可重试、额度或鉴权错误）。
//! 设计纪律：
//! 1) 禁用 emoji 充当结构图标，一律 SF Symbols 矢量图标；
//! 2) 文本对比度 >= 4.5:1，正文一律 labelColor，语义色只做点状信号且必伴随文字；
//! 3) 错误提示给原因 + 恢复路径（错误浮层横幅附「重试」或「打开系统设置」按钮）；
//! 4) 加载/禁用状态可见：处理中禁用录制按钮、显示阶段进度与进度条；
//! 5) 8pt 间距节奏、卡片圆角 16、桌面按钮高 28–32 pt。
//! 录音中发言流只做增量追加；电平每秒不超过 10 帧重绘；空闲不重绘。
use crate::asr;
use crate::config::Config;
use crate::glossary;
use crate::pipeline::{self, PipelineResult, Workspace};
use crate::realtime::{RealtimeSession, RealtimeState};
use crate::recorder::{self, Recorder};
use crate::revise;
use crate::segment;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    NSApplication,
    NSApplicationActivationPolicy, NSApplicationDelegate, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSBezelStyle, NSBezierPath, NSBorderType,
    NSButton, NSButtonType, NSCellImagePosition, NSColor, NSControlSize, NSControlStateValueOff,
    NSControlStateValueOn, NSFont,
    NSFontAttributeName, NSForegroundColorAttributeName, NSImage, NSImageScaling, NSImageView,
    NSImageSymbolConfiguration, NSLineBreakMode, NSMenu, NSMenuItem, NSModalResponseOK,
    NSMutableParagraphStyle, NSOpenPanel, NSParagraphStyle, NSParagraphStyleAttributeName,
    NSPopUpButton, NSProgressIndicator, NSProgressIndicatorStyle, NSSavePanel, NSScrollerStyle, NSScrollView,
    NSSecureTextField, NSShadow, NSStatusBar, NSStatusItem, NSTextAlignment, NSTextField, NSTextView,
    NSTextViewDelegate, NSTextDelegate, NSTitlebarSeparatorStyle, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
    NSWindowTitleVisibility, NSEvent, NSLinkAttributeName, NSToolTipAttributeName, NSWorkspace,
};
use objc2_foundation::{
    NSAttributedStringKey, NSArray, NSDate, NSDateFormatter, NSDistributedNotificationCenter,
    NSDictionary, NSMutableAttributedString, NSNotification, NSObject, NSObjectProtocol, NSPoint,
    NSRange, NSRect, NSSize, NSString, NSTimer, NSURL, NSUserDefaults,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MARGIN: f64 = 24.0;
const GAP: f64 = 16.0;
const WIN_W: f64 = 1080.0;
const WIN_H: f64 = 760.0;
const MIN_W: f64 = 900.0;
const MIN_H: f64 = 620.0;

// ---------------- 状态模型 ----------------

enum Phase {
    Idle,
    RequestingPermission,
    Recording,
    Finishing {
        stage: String,
    },
    UploadFailed {
        message: String,
    },
    AuthOrQuota {
        kind: String,
        message: String,
    },
    PermissionDenied {
        message: String,
    },
    Done(PipelineResult),
    Failed {
        message: String,
    },
}

enum FinishOutcome {
    Ok(PipelineResult),
    Failed(String),
    NeedsRetry {
        message: String,
        kind: Option<String>,
        failed: usize,
    },
}

#[derive(Default)]
struct FinishSlot {
    progress: String,
    outcome: Option<FinishOutcome>,
}

#[derive(Clone)]
struct LiveLine {
    start: f64,
    speaker: String,
    text: String,
    pending: bool,
}

/// 成稿渲染中一条发言在属性字符串里的字符区间，以及对应的 Markdown 原始行号。
#[derive(Clone, Debug)]
struct SegRange {
    start: usize,
    end: usize,
    line: usize,
}

/// 单段改说话人对话框当前编辑的上下文：Markdown 行号与发言序号（对应 07 终稿语音段下标）。
#[derive(Clone, Debug)]
struct SegEditCtx {
    line: usize,
    seg_idx: usize,
}

struct AppIvars {
    mtm: MainThreadMarker,
    target_ptr: Cell<*const AnyObject>,
    cfg: RefCell<Config>,
    ws: RefCell<Option<Workspace>>,
    recorder: RefCell<Option<Recorder>>,
    phase: RefCell<Phase>,
    finish: Arc<Mutex<FinishSlot>>,
    retry_session: Arc<Mutex<Option<RealtimeSession>>>,
    test_result: Arc<Mutex<Option<(String, bool)>>>,
    last_seen: Cell<usize>,
    live_error: RefCell<Option<String>>,
    recording_start: Cell<Option<Instant>>,
    last_level_draw: Cell<Instant>,
    last_seconds: Cell<u64>,
    quitting: Cell<bool>,
    recent_names: RefCell<Vec<String>>,
    /// 导入/录音事由提示：收尾归档时若成稿没有可用概要，则用它拼目标文件夹名
    stage_hint: RefCell<Option<String>>,
    /// 发言流当前展示的来源（Markdown 成稿或实时行），外观切换时据此重排富文本
    stream_md: RefCell<Option<String>>,
    stream_live: RefCell<Vec<LiveLine>>,
    /// 成稿模式下每条发言在文本中的字符区间（用于双击定位到具体发言）
    seg_ranges: RefCell<Vec<SegRange>>,
    /// 单段改说话人对话框状态
    seg_ctx: RefCell<Option<SegEditCtx>>,
    seg_ids: RefCell<Vec<String>>,
    /// 说话人下拉菜单当前作用的发言上下文
    menu_ctx: RefCell<Option<SegEditCtx>>,
    empty_visible: Cell<bool>,
    window: OnceCell<Retained<NSWindow>>,
    settings_window: OnceCell<Retained<NSWindow>>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    timer: OnceCell<Retained<NSTimer>>,
    // 头部
    app_badge: OnceCell<Retained<ShapeView>>,
    app_badge_icon: OnceCell<Retained<NSImageView>>,
    header_title: OnceCell<Retained<NSTextField>>,
    settings_btn: OnceCell<Retained<NSButton>>,
    import_btn: OnceCell<Retained<NSButton>>,
    audio_btn: OnceCell<Retained<NSButton>>,
    export_btn: OnceCell<Retained<NSButton>>,
    // 会议信息卡
    id_card: OnceCell<Retained<ShapeView>>,
    eyebrow_field: OnceCell<Retained<NSTextField>>,
    title_field: OnceCell<Retained<NSTextField>>,
    meta_field: OnceCell<Retained<NSTextField>>,
    recent_caption: OnceCell<Retained<NSTextField>>,
    recent_popup: OnceCell<Retained<NSPopUpButton>>,
    open_btn: OnceCell<Retained<NSButton>>,
    // 控制卡
    ctrl_card: OnceCell<Retained<ShapeView>>,
    record_btn: OnceCell<Retained<RecordButton>>,
    record_caption: OnceCell<Retained<NSTextField>>,
    status_dot: OnceCell<Retained<ShapeView>>,
    status_label: OnceCell<Retained<NSTextField>>,
    timer_field: OnceCell<Retained<NSTextField>>,
    level_caption: OnceCell<Retained<NSTextField>>,
    level: OnceCell<Retained<LevelMeter>>,
    mic_hint: OnceCell<Retained<NSTextField>>,
    progress: OnceCell<Retained<NSProgressIndicator>>,
    stage_field: OnceCell<Retained<NSTextField>>,
    // 转写卡片
    trans_card: OnceCell<Retained<ShapeView>>,
    trans_title: OnceCell<Retained<NSTextField>>,
    trans_sub: OnceCell<Retained<NSTextField>>,
    hairline: OnceCell<Retained<ShapeView>>,
    stream: OnceCell<Retained<StreamView>>,
    stream_scroll: OnceCell<Retained<NSScrollView>>,
    empty_icon: OnceCell<Retained<NSImageView>>,
    empty_title: OnceCell<Retained<NSTextField>>,
    empty_hint: OnceCell<Retained<NSTextField>>,
    // 说话人条
    speaker_card: OnceCell<Retained<ShapeView>>,
    speaker_icon: OnceCell<Retained<NSImageView>>,
    speaker_caption: OnceCell<Retained<NSTextField>>,
    speaker_label: OnceCell<Retained<NSTextField>>,
    speaker_btn: OnceCell<Retained<NSButton>>,
    // 错误浮层
    error_card: OnceCell<Retained<ShapeView>>,
    error_icon: OnceCell<Retained<NSImageView>>,
    error_label: OnceCell<Retained<NSTextField>>,
    error_btn: OnceCell<Retained<NSButton>>,
    // 说话人对话框
    spk_window: OnceCell<Retained<NSWindow>>,
    spk_popup: OnceCell<Retained<NSPopUpButton>>,
    spk_field: OnceCell<Retained<NSTextField>>,
    spk_result: OnceCell<Retained<NSTextField>>,
    spk_ids: RefCell<Vec<String>>,
    // 单段改说话人对话框
    seg_window: OnceCell<Retained<NSWindow>>,
    seg_popup: OnceCell<Retained<NSPopUpButton>>,
    seg_field: OnceCell<Retained<NSTextField>>,
    seg_preview: OnceCell<Retained<NSTextField>>,
    seg_excerpt: OnceCell<Retained<NSTextField>>,
    seg_result: OnceCell<Retained<NSTextField>>,
    // 设置窗口
    cfg_asr_base: OnceCell<Retained<NSTextField>>,
    cfg_asr_key: OnceCell<Retained<NSSecureTextField>>,
    cfg_asr_model: OnceCell<Retained<NSTextField>>,
    cfg_llm_base: OnceCell<Retained<NSTextField>>,
    cfg_llm_key: OnceCell<Retained<NSSecureTextField>>,
    cfg_llm_model: OnceCell<Retained<NSTextField>>,
    cfg_proxy: OnceCell<Retained<NSTextField>>,
    cfg_proxy_enabled: OnceCell<Retained<NSButton>>,
    cfg_data_root: OnceCell<Retained<NSTextField>>,
    cfg_result: OnceCell<Retained<NSTextField>>,
}

impl std::fmt::Debug for AppIvars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppIvars").finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct DelegateIvars {
    app: RefCell<Option<AppIvars>>,
}

// ---------------- 自绘控件 ----------------

#[derive(Default)]
struct ShapeIvars {
    /// 语义基色（不预先解析）+ 透明度；透明度必须在绘制时叠加，
    /// 否则 colorWithAlphaComponent 会在创建时把动态色冻结成启动时的外观。
    fill: RefCell<Option<(Retained<NSColor>, f64)>>,
    border: RefCell<Option<(Retained<NSColor>, f64)>>,
    radius: Cell<f64>,
    border_width: Cell<f64>,
}

define_class!(
    // SAFETY: NSView 子类；只在主线程创建与绘制。
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ShapeIvars]
    struct ShapeView;

    unsafe impl NSObjectProtocol for ShapeView {}

    impl ShapeView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let b = self.bounds();
            let r = self
                .ivars()
                .radius
                .get()
                .min(b.size.height / 2.0)
                .min(b.size.width / 2.0);
            if let Some((base, alpha)) = self.ivars().fill.borrow().clone() {
                // 在绘制时按当前外观解析并叠加透明度，系统深浅色切换后重绘即生效。
                let fill = if alpha < 1.0 {
                    base.colorWithAlphaComponent(alpha)
                } else {
                    base
                };
                fill.setFill();
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(b, r, r).fill();
            }
            let bw = self.ivars().border_width.get();
            if bw > 0.0 {
                if let Some((base, alpha)) = self.ivars().border.borrow().clone() {
                    let border = if alpha < 1.0 {
                        base.colorWithAlphaComponent(alpha)
                    } else {
                        base
                    };
                    let inset = bw / 2.0;
                    let rect = NSRect::new(
                        NSPoint::new(b.origin.x + inset, b.origin.y + inset),
                        NSSize::new(
                            (b.size.width - bw).max(0.0),
                            (b.size.height - bw).max(0.0),
                        ),
                    );
                    border.setStroke();
                    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                        rect,
                        (r - inset).max(0.0),
                        (r - inset).max(0.0),
                    );
                    path.setLineWidth(bw);
                    path.stroke();
                }
            }
        }

        #[unsafe(method(viewDidChangeEffectiveAppearance))]
        fn view_did_change_effective_appearance(&self) {
            // 外观切换后重绘，drawRect 内按新外观解析语义色。
            self.setNeedsDisplay(true);
        }
    }
);

impl ShapeView {
    fn new(mtm: MainThreadMarker, radius: f64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ShapeIvars {
            radius: Cell::new(radius),
            ..Default::default()
        });
        let this: Retained<Self> = unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0))]
        };
        this
    }

    fn set_fill(&self, color: Option<Retained<NSColor>>) {
        self.set_fill_alpha(color, 1.0);
    }

    fn set_fill_alpha(&self, color: Option<Retained<NSColor>>, alpha: f64) {
        self.ivars().fill.replace(color.map(|c| (c, alpha)));
        self.setNeedsDisplay(true);
    }

    fn set_border(&self, color: Option<Retained<NSColor>>, width: f64) {
        self.set_border_alpha(color, 1.0, width);
    }

    fn set_border_alpha(&self, color: Option<Retained<NSColor>>, alpha: f64, width: f64) {
        self.ivars().border.replace(color.map(|c| (c, alpha)));
        self.ivars().border_width.set(width);
        self.setNeedsDisplay(true);
    }
}

#[derive(Default)]
struct StreamIvars {
    target: Cell<*const AnyObject>,
}

define_class!(
    // SAFETY: NSTextView 子类；只在主线程创建与使用。
    #[unsafe(super = NSTextView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = StreamIvars]
    struct StreamView;

    unsafe impl NSObjectProtocol for StreamView {}

    impl StreamView {
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            // 双击任意一条发言：把字符位置交给应用，弹出「修改本段说话人」。
            if event.clickCount() == 2 {
                let pt = self.convertPoint_fromView(event.locationInWindow(), None);
                let idx = self.characterIndexForInsertionAtPoint(pt);
                let target = self.ivars().target.get();
                if !target.is_null() {
                    unsafe {
                        let _: () = msg_send![target, onStreamDoubleClick: idx as isize];
                    }
                    return;
                }
            }
            unsafe {
                let _: () = msg_send![super(self), mouseDown: event];
            }
        }
    }
);

impl StreamView {
    fn new(mtm: MainThreadMarker, target: *const AnyObject) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(StreamIvars {
            target: Cell::new(target),
        });
        unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0))]
        }
    }
}

#[derive(Default)]
struct RecordButtonIvars {
    mode: Cell<u8>,
    pulse: Cell<f64>,
}

define_class!(
    // SAFETY: NSButton 子类；只在主线程创建与绘制。
    #[unsafe(super = NSButton)]
    #[thread_kind = MainThreadOnly]
    #[ivars = RecordButtonIvars]
    struct RecordButton;

    unsafe impl NSObjectProtocol for RecordButton {}

    impl RecordButton {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let b = self.bounds();
            let cx = b.size.width / 2.0;
            let cy = b.size.height / 2.0;
            let mode = if self.isEnabled() {
                self.ivars().mode.get()
            } else {
                2
            };
            let halo_r = 33.0;
            let halo = NSRect::new(
                NSPoint::new(cx - halo_r, cy - halo_r),
                NSSize::new(halo_r * 2.0, halo_r * 2.0),
            );
            let main_r = 28.0;
            let main = NSRect::new(
                NSPoint::new(cx - main_r, cy - main_r),
                NSSize::new(main_r * 2.0, main_r * 2.0),
            );
            let (icon_name, icon_size) = match mode {
                1 => {
                    let a = 0.10 + 0.10 * (0.5 + 0.5 * self.ivars().pulse.get());
                    NSColor::systemRedColor()
                        .colorWithAlphaComponent(a)
                        .setFill();
                    NSBezierPath::bezierPathWithOvalInRect(halo).fill();
                    NSColor::systemRedColor().setFill();
                    NSBezierPath::bezierPathWithOvalInRect(main).fill();
                    ("stop.fill", 18.0)
                }
                0 => {
                    NSColor::systemIndigoColor()
                        .colorWithAlphaComponent(0.16)
                        .setFill();
                    NSBezierPath::bezierPathWithOvalInRect(halo).fill();
                    NSColor::systemIndigoColor().setFill();
                    NSBezierPath::bezierPathWithOvalInRect(main).fill();
                    ("mic.fill", 22.0)
                }
                _ => {
                    NSColor::systemGrayColor()
                        .colorWithAlphaComponent(0.18)
                        .setFill();
                    NSBezierPath::bezierPathWithOvalInRect(halo).fill();
                    NSColor::systemGrayColor()
                        .colorWithAlphaComponent(0.55)
                        .setFill();
                    NSBezierPath::bezierPathWithOvalInRect(main).fill();
                    ("mic.fill", 22.0)
                }
            };
            let img = symbol_image_tinted(icon_name, icon_size, 0.3, NSColor::whiteColor());
            let sz = img.size();
            img.drawInRect(NSRect::new(
                NSPoint::new(cx - sz.width / 2.0, cy - sz.height / 2.0),
                sz,
            ));
        }
    }
);

impl RecordButton {
    fn new(mtm: MainThreadMarker, target: &AnyObject, action: Sel) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(RecordButtonIvars::default());
        let this: Retained<Self> = unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(68.0, 68.0))]
        };
        this.setButtonType(NSButtonType::MomentaryPushIn);
        this.setBordered(false);
        this.setTitle(&ns(""));
        unsafe {
            this.setTarget(Some(target));
            this.setAction(Some(action));
        }
        this.setToolTip(Some(&ns("开始或停止录音")));
        this
    }

    fn set_mode(&self, mode: u8) {
        self.ivars().mode.set(mode);
        if mode != 1 {
            self.ivars().pulse.set(0.0);
        }
        let _: () = unsafe { msg_send![self, setNeedsDisplay: true] };
    }

    fn set_pulse(&self, v: f64) {
        self.ivars().pulse.set(v);
        let _: () = unsafe { msg_send![self, setNeedsDisplay: true] };
    }
}

#[derive(Default)]
struct LevelMeterIvars {
    level: Cell<f64>,
}

define_class!(
    // SAFETY: NSView 子类；只在主线程创建与绘制。
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = LevelMeterIvars]
    struct LevelMeter;

    unsafe impl NSObjectProtocol for LevelMeter {}

    impl LevelMeter {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let b = self.bounds();
            if b.size.width <= 0.0 || b.size.height <= 0.0 {
                return;
            }
            let r = b.size.height / 2.0;
            NSColor::systemFillColor().setFill();
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(b, r, r).fill();
            let lv = self.ivars().level.get().clamp(0.0, 1.0);
            if lv > 0.005 {
                let w = (b.size.width * lv).max(b.size.height);
                let rect = NSRect::new(b.origin, NSSize::new(w, b.size.height));
                let color = if lv < 0.7 {
                    NSColor::systemIndigoColor()
                } else if lv < 0.9 {
                    NSColor::systemOrangeColor()
                } else {
                    NSColor::systemRedColor()
                };
                color.setFill();
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, r, r).fill();
            }
        }
    }
);

impl LevelMeter {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(LevelMeterIvars::default());
        let this: Retained<Self> = unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(10.0, 8.0))]
        };
        this
    }

    fn set_level(&self, v: f64) {
        self.ivars().level.set(v);
        self.setNeedsDisplay(true);
    }
}

// ---------------- 基础工具 ----------------

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn any_ptr<T>(x: &T) -> &AnyObject {
    unsafe { &*(x as *const T as *const AnyObject) }
}

fn ms_graphic() -> Retained<NSImage> {
    let img =
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("mic.fill"), Some(&ns("录音")))
            .unwrap_or_else(NSImage::new);
    img.setTemplate(true);
    img
}

fn symbol_image(name: &str, size: f64, weight: f64) -> Retained<NSImage> {
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), Some(&ns(name)))
        .unwrap_or_else(NSImage::new);
    let cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, weight);
    let img = base.imageWithSymbolConfiguration(&cfg).unwrap_or(base);
    img.setTemplate(true);
    img
}

fn symbol_image_tinted(
    name: &str,
    size: f64,
    weight: f64,
    color: Retained<NSColor>,
) -> Retained<NSImage> {
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), Some(&ns(name)))
        .unwrap_or_else(NSImage::new);
    let colors = NSArray::from_retained_slice(&[color]);
    let pal = NSImageSymbolConfiguration::configurationWithPaletteColors(&colors);
    let size_cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, weight);
    let cfg = size_cfg.configurationByApplyingConfiguration(&pal);
    let img = base.imageWithSymbolConfiguration(&cfg).unwrap_or(base);
    img.setTemplate(false);
    img
}

fn make_symbol_view(
    mtm: MainThreadMarker,
    name: &str,
    size: f64,
    weight: f64,
    color: &NSColor,
) -> Retained<NSImageView> {
    let v = NSImageView::new(mtm);
    v.setImage(Some(&symbol_image(name, size, weight)));
    v.setContentTintColor(Some(color));
    v.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    v
}

fn frame(x: f64, y_top: f64, w: f64, h: f64, container_h: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(x, container_h - y_top - h),
        NSSize::new(w, h),
    )
}

fn label(
    mtm: MainThreadMarker,
    text: &str,
    size: f64,
    weight: f64,
    color: &NSColor,
) -> Retained<NSTextField> {
    let f = NSTextField::labelWithString(&ns(text), mtm);
    f.setFont(Some(&NSFont::systemFontOfSize_weight(size, weight)));
    f.setTextColor(Some(color));
    f
}

fn make_button(
    mtm: MainThreadMarker,
    title: &str,
    target: &AnyObject,
    action: Sel,
    enabled: bool,
) -> Retained<NSButton> {
    let b = unsafe { NSButton::buttonWithTitle_target_action(&ns(title), Some(target), Some(action), mtm) };
    b.setBezelStyle(NSBezelStyle::Push);
    b.setControlSize(NSControlSize::Regular);
    b.setEnabled(enabled);
    b
}

fn make_tool_button(
    mtm: MainThreadMarker,
    title: &str,
    symbol: &str,
    target: &AnyObject,
    action: Sel,
    enabled: bool,
) -> Retained<NSButton> {
    let b = unsafe { NSButton::buttonWithTitle_target_action(&ns(title), Some(target), Some(action), mtm) };
    b.setBezelStyle(NSBezelStyle::AccessoryBarAction);
    b.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, 0.0)));
    b.setEnabled(enabled);
    if !symbol.is_empty() {
        let img = symbol_image(symbol, 15.0, 0.0);
        b.setImage(Some(&img));
        b.setImagePosition(if title.is_empty() {
            NSCellImagePosition::ImageOnly
        } else {
            NSCellImagePosition::ImageLeading
        });
    }
    b
}

fn make_field(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let f = NSTextField::textFieldWithString(&ns(""), mtm);
    f.setFont(Some(&NSFont::systemFontOfSize(13.0)));
    f
}

fn make_card(mtm: MainThreadMarker) -> Retained<ShapeView> {
    let c = ShapeView::new(mtm, 16.0);
    c.set_fill_alpha(Some(NSColor::controlBackgroundColor()), 0.68);
    c.set_border_alpha(Some(NSColor::separatorColor()), 0.42, 1.0);
    let sh = NSShadow::new();
    sh.setShadowBlurRadius(18.0);
    sh.setShadowOffset(NSSize::new(0.0, -5.0));
    sh.setShadowColor(Some(&NSColor::blackColor().colorWithAlphaComponent(0.06)));
    c.setShadow(Some(&sh));
    c
}

/// 读取系统当前深浅色偏好（全局域 AppleInterfaceStyle：存在且为 Dark 即深色）。
fn system_is_dark() -> bool {
    NSUserDefaults::standardUserDefaults()
        .stringForKey(&ns("AppleInterfaceStyle"))
        .map(|s| s.to_string().eq_ignore_ascii_case("dark"))
        .unwrap_or(false)
}

/// 把应用外观显式对齐到系统当前深浅色（启动时与系统切换通知时调用）。
fn apply_system_appearance(mtm: MainThreadMarker) {
    let name = if system_is_dark() {
        unsafe { NSAppearanceNameDarkAqua }
    } else {
        unsafe { NSAppearanceNameAqua }
    };
    let appearance = NSAppearance::appearanceNamed(name);
    let app = NSApplication::sharedApplication(mtm);
    app.setAppearance(appearance.as_deref());
    for w in app.windows().iter() {
        w.setAppearance(appearance.as_deref());
    }
}

fn make_frosted_window(
    mtm: MainThreadMarker,
    title: &str,
    w: f64,
    h: f64,
    resizable: bool,
) -> (Retained<NSWindow>, Retained<NSVisualEffectView>) {
    let mut style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::FullSizeContentView;
    if resizable {
        style |= NSWindowStyleMask::Resizable;
    }
    let win = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    win.setTitle(&ns(title));
    win.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    win.setTitlebarAppearsTransparent(true);
    win.setTitlebarSeparatorStyle(NSTitlebarSeparatorStyle::None);
    win.setMovableByWindowBackground(true);
    win.setOpaque(false);
    win.setBackgroundColor(Some(&NSColor::clearColor()));
    unsafe {
        win.setReleasedWhenClosed(false);
    }
    win.center();
    let root = NSVisualEffectView::new(mtm);
    root.setMaterial(NSVisualEffectMaterial::UnderWindowBackground);
    root.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    root.setState(NSVisualEffectState::Active);
    root.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)));
    root.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    win.setContentView(Some(&root));
    (win, root)
}

/// 实时片段的展示名：优先用录音中人工设定的名称，其次用片段自带展示名，再退回内部标号的默认展示名。
fn live_speaker_name(st: &RealtimeState, raw: &str, fallback: &str) -> String {
    if let Some(n) = st.speaker_names.get(raw) {
        if !n.trim().is_empty() {
            return n.clone();
        }
    }
    if fallback.is_empty() {
        segment::pretty_speaker(raw)
    } else {
        fallback.to_string()
    }
}

// ---------------- 成稿排版（Markdown → 属性字符串） ----------------

fn empty_attr() -> Retained<NSMutableAttributedString> {
    NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &ns(""))
}

fn make_para(line_spacing: f64, para_spacing: f64, before: f64) -> Retained<NSMutableParagraphStyle> {
    let p = NSMutableParagraphStyle::new();
    p.setLineSpacing(line_spacing);
    p.setParagraphSpacing(para_spacing);
    if before > 0.0 {
        p.setParagraphSpacingBefore(before);
    }
    p
}

fn push_run(
    out: &NSMutableAttributedString,
    text: &str,
    font: &NSFont,
    color: &NSColor,
    para: &NSParagraphStyle,
) {
    let s = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &ns(text));
    let range = NSRange::new(0, s.length());
    if range.length > 0 {
        unsafe {
            s.addAttribute_value_range(NSFontAttributeName, any_ptr(font), range);
            s.addAttribute_value_range(NSForegroundColorAttributeName, any_ptr(color), range);
            s.addAttribute_value_range(NSParagraphStyleAttributeName, any_ptr(para), range);
        }
    }
    out.appendAttributedString(&s);
}

fn speaker_dot_color(name: &str) -> Retained<NSColor> {
    let palette = [
        NSColor::systemIndigoColor(),
        NSColor::systemPinkColor(),
        NSColor::systemOrangeColor(),
        NSColor::systemGreenColor(),
        NSColor::systemPurpleColor(),
        NSColor::systemBlueColor(),
    ];
    let h: u64 = name
        .bytes()
        .fold(0u64, |a, b| a.wrapping_mul(131).wrapping_add(b as u64));
    palette[(h as usize) % palette.len()].clone()
}

/// 单条发言：上行「时间戳 + 彩色圆点 + 说话人」，下行正文。
/// `link_url` 非空时，说话人名字变成可点击的链接并在名字后显示下拉提示符 `▾`。
fn push_segment(
    out: &NSMutableAttributedString,
    ts: &str,
    speaker: &str,
    text: &str,
    pending: bool,
    link_url: Option<&str>,
) {
    let dot = speaker_dot_color(speaker);
    let head_para = make_para(2.0, 2.0, 0.0);
    let mono = NSFont::monospacedDigitSystemFontOfSize_weight(12.0, 0.23);
    let semi = NSFont::systemFontOfSize_weight(12.5, 0.3);
    let secondary = NSColor::secondaryLabelColor();
    push_run(out, ts, &mono, &secondary, &head_para);
    push_run(out, "   ", &mono, &secondary, &head_para);
    push_run(
        out,
        "● ",
        &NSFont::systemFontOfSize_weight(9.0, 0.0),
        &dot,
        &head_para,
    );
    let link_start = out.length();
    push_run(out, speaker, &semi, &NSColor::labelColor(), &head_para);
    if link_url.is_some() {
        push_run(
            out,
            " ▾",
            &NSFont::systemFontOfSize_weight(10.5, 0.0),
            &NSColor::tertiaryLabelColor(),
            &head_para,
        );
    }
    let link_end = out.length();
    if let Some(url) = link_url {
        if let Some(ns_url) = NSURL::URLWithString(&ns(url)) {
            let r = NSRange::new(link_start, link_end - link_start);
            let tip = ns("点击修改本段说话人");
            unsafe {
                out.addAttribute_value_range(NSLinkAttributeName, any_ptr(&*ns_url), r);
                out.addAttribute_value_range(NSToolTipAttributeName, any_ptr(&*tip), r);
            }
        }
    }
    if pending {
        push_run(
            out,
            "   待确认",
            &NSFont::systemFontOfSize_weight(11.0, 0.0),
            &NSColor::tertiaryLabelColor(),
            &head_para,
        );
    }
    push_run(out, "\n", &mono, &secondary, &head_para);

    let body_para = make_para(4.0, 16.0, 0.0);
    let body_font = NSFont::systemFontOfSize_weight(14.5, 0.0);
    push_run(out, text, &body_font, &NSColor::labelColor(), &body_para);
    push_run(out, "\n", &body_font, &NSColor::labelColor(), &body_para);
}

fn render_live_lines(lines: &[LiveLine]) -> Retained<NSMutableAttributedString> {
    let out = empty_attr();
    for l in lines {
        push_segment(
            &out,
            &segment::fmt_time(l.start),
            &l.speaker,
            &l.text,
            l.pending,
            None,
        );
    }
    out
}

/// 行内 Markdown 简化渲染：`**粗体**` 与 `` `等宽` ``。
fn push_inline(
    out: &NSMutableAttributedString,
    text: &str,
    size: f64,
    color: &NSColor,
    para: &objc2_app_kit::NSParagraphStyle,
) {
    let plain_font = NSFont::systemFontOfSize_weight(size, 0.0);
    let bold_font = NSFont::systemFontOfSize_weight(size, 0.35);
    let code_font = NSFont::monospacedSystemFontOfSize_weight(12.5, 0.0);
    let chars: Vec<char> = text.chars().collect();
    let mut plain = String::new();
    let mut idx = 0usize;
    while idx < chars.len() {
        if chars[idx] == '*' && idx + 1 < chars.len() && chars[idx + 1] == '*' {
            if let Some(end) = chars[idx + 2..]
                .windows(2)
                .position(|w| w[0] == '*' && w[1] == '*')
            {
                push_run(out, &plain, &plain_font, color, para);
                plain.clear();
                let inner: String = chars[idx + 2..idx + 2 + end].iter().collect();
                push_run(out, &inner, &bold_font, color, para);
                idx = idx + 2 + end + 2;
                continue;
            }
        }
        if chars[idx] == '`' {
            if let Some(end) = chars[idx + 1..].iter().position(|&c| c == '`') {
                push_run(out, &plain, &plain_font, color, para);
                plain.clear();
                let inner: String = chars[idx + 1..idx + 1 + end].iter().collect();
                push_run(out, &inner, &code_font, &NSColor::secondaryLabelColor(), para);
                idx = idx + 1 + end + 1;
                continue;
            }
        }
        plain.push(chars[idx]);
        idx += 1;
    }
    push_run(out, &plain, &plain_font, color, para);
}

fn render_markdown(md: &str) -> (Retained<NSMutableAttributedString>, Vec<SegRange>) {
    let out = empty_attr();
    let mut ranges: Vec<SegRange> = Vec::new();
    let lines: Vec<&str> = md.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let cur_line = i;
        let trimmed = lines[i].trim();
        i += 1;
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("# ") {
            // H1 已由「会议信息卡」承担，正文不重复呈现
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("## ") {
            let para = make_para(0.0, 6.0, 8.0);
            push_run(
                &out,
                &format!("{}\n", heading.trim()),
                &NSFont::systemFontOfSize_weight(12.0, 0.3),
                &NSColor::secondaryLabelColor(),
                &para,
            );
            continue;
        }
        if let Some(heading) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("#### "))
        {
            let para = make_para(4.0, 4.0, 4.0);
            push_inline(
                &out,
                &format!("{}\n", heading.trim()),
                13.0,
                &NSColor::secondaryLabelColor(),
                &para,
            );
            continue;
        }
        if trimmed == "---" || trimmed == "***" {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- **") {
            if let Some((ts, after)) = rest.split_once("**") {
                let after = after.trim_start();
                if let Some((speaker, text)) = after.split_once('：').or_else(|| after.split_once(':'))
                {
                    let start = out.length();
                    let ord = ranges.len();
                    let link = format!("mtseg://{ord}");
                    push_segment(
                        &out,
                        ts.trim(),
                        speaker.trim(),
                        text.trim(),
                        false,
                        Some(&link),
                    );
                    ranges.push(SegRange {
                        start,
                        end: out.length(),
                        line: cur_line,
                    });
                    continue;
                }
            }
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            let mut parts = vec![rest.trim().to_string()];
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some(r2) = t.strip_prefix("- ") {
                    if r2.starts_with("**") {
                        break;
                    }
                    parts.push(r2.trim().to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            let para = make_para(3.0, 12.0, 0.0);
            push_run(
                &out,
                &format!("{}\n", parts.join("   ·   ")),
                &NSFont::systemFontOfSize_weight(12.0, 0.0),
                &NSColor::secondaryLabelColor(),
                &para,
            );
            continue;
        }
        let para = make_para(4.0, 12.0, 0.0);
        push_inline(
            &out,
            &format!("{trimmed}\n"),
            14.5,
            &NSColor::labelColor(),
            &para,
        );
    }
    (out, ranges)
}

/// 解析管线格式的发言行：`- **00:00:01** 说话人：正文`。
fn parse_md_segment_line(line: &str) -> Option<(String, String, String)> {
    let t = line.trim();
    let rest = t.strip_prefix("- **")?;
    let (ts, after) = rest.split_once("**")?;
    let after = after.trim_start();
    let (speaker, text) = after.split_once('：').or_else(|| after.split_once(':'))?;
    let ts = ts.trim();
    let speaker = speaker.trim();
    if ts.is_empty() || speaker.is_empty() {
        return None;
    }
    Some((ts.to_string(), speaker.to_string(), text.trim().to_string()))
}

/// 从展示用 Markdown 中统计说话人出现次数。
/// 兼容两种格式：妙记逐字稿 `**名字** \`00:00:01\`` 与管线成稿 `- **00:00:01** 名字：正文`。
fn md_speaker_counts(md: &str) -> Vec<(String, usize)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut add = |name: &str, counts: &mut Vec<(String, usize)>| {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if let Some(e) = counts.iter_mut().find(|(n, _)| n == name) {
            e.1 += 1;
        } else {
            counts.push((name.to_string(), 1));
        }
    };
    for line in md.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("**") {
            if let Some(idx) = rest.find("**") {
                let name = &rest[..idx];
                let after = rest[idx + 2..].trim_start();
                if after.starts_with('`') && !name.trim().is_empty() {
                    add(name, &mut counts);
                    continue;
                }
            }
        }
        if let Some(rest) = t.strip_prefix("- **") {
            if let Some(idx) = rest.find("**") {
                let after = rest[idx + 2..].trim_start();
                if let Some((name, _)) = after.split_once('：').or_else(|| after.split_once(':')) {
                    add(name, &mut counts);
                }
            }
        }
    }
    counts
}

// ---------------- 类定义 ----------------

define_class!(
    // SAFETY: NSObject 无子类化要求；Delegate 不实现 Drop。
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = DelegateIvars]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSWindowDelegate for Delegate {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                if ivars.quitting.get() {
                    return;
                }
                ivars.quitting.set(true);
                ivars.stop_recording_if_needed();
            }
            unsafe {
                NSApplication::sharedApplication(self.mtm()).terminate(None);
            }
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.layout();
            }
        }
    }

    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn applicationDidFinishLaunching(&self, _notification: &NSNotification) {
            let mtm = self.mtm();
            let po: &ProtocolObject<dyn NSApplicationDelegate> = ProtocolObject::from_ref(self);
            let target: &AnyObject = po.as_ref();
            let win_del: &ProtocolObject<dyn NSWindowDelegate> = ProtocolObject::from_ref(self);
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.build_ui(mtm, target, win_del);
            }
            // 监听系统深浅色切换（分布式通知），实时刷新应用外观。
            let center = NSDistributedNotificationCenter::defaultCenter();
            unsafe {
                center.addObserver_selector_name_object(
                    target,
                    sel!(themeChanged:),
                    Some(&ns("AppleInterfaceThemeChangedNotification")),
                    None,
                );
            }
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn applicationShouldTerminateAfterLastWindowClosed(
            &self,
            _sender: &NSApplication,
        ) -> bool {
            false
        }
    }

    unsafe impl NSTextDelegate for Delegate {}

    unsafe impl NSTextViewDelegate for Delegate {
        #[unsafe(method(textView:clickedOnLink:atIndex:))]
        fn text_view_clicked_on_link_at_index(
            &self,
            _text_view: &NSTextView,
            link: &AnyObject,
            _char_index: usize,
        ) -> objc2::runtime::Bool {
            if let Some(url) = link.downcast_ref::<NSURL>() {
                if let Some(s) = url.absoluteString() {
                    let s = s.to_string();
                    if let Some(rest) = s.strip_prefix("mtseg://") {
                        if let Ok(ord) = rest.parse::<usize>() {
                            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                                ivars.open_seg_speaker_menu(ord);
                            }
                            return objc2::runtime::Bool::YES;
                        }
                    }
                }
            }
            objc2::runtime::Bool::NO
        }
    }

    impl Delegate {
        #[unsafe(method(themeChanged:))]
        fn theme_changed(&self, _notification: &NSNotification) {
            apply_system_appearance(self.mtm());
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.refresh_stream_colors();
            }
        }

        #[unsafe(method(onRecord:))]
        fn on_record(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_record_clicked();
            }
        }

        #[unsafe(method(onRetry:))]
        fn on_retry(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_retry_clicked();
            }
        }

        #[unsafe(method(onSettings:))]
        fn on_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.open_settings();
            }
        }

        #[unsafe(method(onEditSpeakers:))]
        fn on_edit_speakers(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.open_speaker_dialog();
            }
        }

        #[unsafe(method(onSpeakerPick:))]
        fn on_speaker_pick(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_speaker_pick();
            }
        }

        #[unsafe(method(onSpeakerApply:))]
        fn on_speaker_apply(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_speaker_apply();
            }
        }

        #[unsafe(method(onSpeakerClose:))]
        fn on_speaker_close(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                if let Some(w) = ivars.spk_window.get() {
                    unsafe {
                        w.performClose(None);
                    }
                }
            }
        }

        #[unsafe(method(onStreamDoubleClick:))]
        fn on_stream_double_click(&self, idx: isize) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_stream_double_click(idx.max(0) as usize);
            }
        }

        #[unsafe(method(onSegPick:))]
        fn on_seg_pick(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_seg_pick();
            }
        }

        #[unsafe(method(onSegApply:))]
        fn on_seg_apply(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_seg_apply();
            }
        }

        #[unsafe(method(onSegClose:))]
        fn on_seg_close(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.close_seg_dialog();
            }
        }

        #[unsafe(method(onPickSpeakerMenu:))]
        fn on_pick_speaker_menu(&self, sender: Option<&NSMenuItem>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                let tag = sender.map(|s| s.tag()).unwrap_or(-2);
                ivars.on_seg_menu_pick(tag);
            }
        }

        #[unsafe(method(onOpenRecord:))]
        fn on_open_record(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_open_record_clicked();
            }
        }

        #[unsafe(method(onExport:))]
        fn on_export(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_export_clicked();
            }
        }

        #[unsafe(method(onOpenAudio:))]
        fn on_open_audio(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_open_audio_clicked();
            }
        }

        #[unsafe(method(onImport:))]
        fn on_import(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.import_audio_file();
            }
        }

        #[unsafe(method(onOpenMicSettings:))]
        fn on_open_mic_settings(&self, _sender: Option<&AnyObject>) {
            recorder::open_mic_settings();
        }

        #[unsafe(method(onRecentChanged:))]
        fn on_recent_changed(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_recent_changed();
            }
        }

        #[unsafe(method(onTick:))]
        fn on_tick(&self, _timer: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_tick();
            }
        }

        #[unsafe(method(onSaveSettings:))]
        fn on_save_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.save_settings();
            }
        }

        #[unsafe(method(onTestConnection:))]
        fn on_test_connection(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.test_connection();
            }
        }

        #[unsafe(method(onProxyToggle:))]
        fn on_proxy_toggle(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                ivars.on_proxy_toggled();
            }
        }

        #[unsafe(method(showWindow:))]
        fn show_window(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                if let Some(w) = ivars.window.get() {
                    w.makeKeyAndOrderFront(None);
                }
                unsafe {
                    NSApplication::sharedApplication(ivars.mtm).activate();
                }
            }
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            if let Some(ivars) = self.ivars().app.borrow().as_ref() {
                if !ivars.quitting.get() {
                    ivars.quitting.set(true);
                    ivars.stop_recording_if_needed();
                }
            }
            unsafe {
                NSApplication::sharedApplication(self.mtm()).terminate(None);
            }
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateIvars::default());
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.ivars().app.replace(Some(AppIvars::new(mtm)));
        this
    }
}

impl AppIvars {
    fn new(mtm: MainThreadMarker) -> Self {
        AppIvars {
            mtm,
            target_ptr: Cell::new(std::ptr::null()),
            cfg: RefCell::new(Config::load()),
            ws: RefCell::new(None),
            recorder: RefCell::new(None),
            phase: RefCell::new(Phase::Idle),
            finish: Arc::new(Mutex::new(FinishSlot::default())),
            retry_session: Arc::new(Mutex::new(None)),
            test_result: Arc::new(Mutex::new(None)),
            last_seen: Cell::new(0),
            live_error: RefCell::new(None),
            recording_start: Cell::new(None),
            last_level_draw: Cell::new(Instant::now() - Duration::from_secs(1)),
            last_seconds: Cell::new(u64::MAX),
            quitting: Cell::new(false),
            recent_names: RefCell::new(Vec::new()),
            stage_hint: RefCell::new(None),
            stream_md: RefCell::new(None),
            stream_live: RefCell::new(Vec::new()),
            seg_ranges: RefCell::new(Vec::new()),
            seg_ctx: RefCell::new(None),
            seg_ids: RefCell::new(Vec::new()),
            menu_ctx: RefCell::new(None),
            empty_visible: Cell::new(false),
            window: OnceCell::new(),
            settings_window: OnceCell::new(),
            status_item: OnceCell::new(),
            timer: OnceCell::new(),
            app_badge: OnceCell::new(),
            app_badge_icon: OnceCell::new(),
            header_title: OnceCell::new(),
            settings_btn: OnceCell::new(),
            import_btn: OnceCell::new(),
            audio_btn: OnceCell::new(),
            export_btn: OnceCell::new(),
            id_card: OnceCell::new(),
            eyebrow_field: OnceCell::new(),
            title_field: OnceCell::new(),
            meta_field: OnceCell::new(),
            recent_caption: OnceCell::new(),
            recent_popup: OnceCell::new(),
            open_btn: OnceCell::new(),
            ctrl_card: OnceCell::new(),
            record_btn: OnceCell::new(),
            record_caption: OnceCell::new(),
            status_dot: OnceCell::new(),
            status_label: OnceCell::new(),
            timer_field: OnceCell::new(),
            level_caption: OnceCell::new(),
            level: OnceCell::new(),
            mic_hint: OnceCell::new(),
            progress: OnceCell::new(),
            stage_field: OnceCell::new(),
            trans_card: OnceCell::new(),
            trans_title: OnceCell::new(),
            trans_sub: OnceCell::new(),
            hairline: OnceCell::new(),
            stream: OnceCell::new(),
            stream_scroll: OnceCell::new(),
            empty_icon: OnceCell::new(),
            empty_title: OnceCell::new(),
            empty_hint: OnceCell::new(),
            speaker_card: OnceCell::new(),
            speaker_icon: OnceCell::new(),
            speaker_caption: OnceCell::new(),
            speaker_label: OnceCell::new(),
            speaker_btn: OnceCell::new(),
            error_card: OnceCell::new(),
            error_icon: OnceCell::new(),
            error_label: OnceCell::new(),
            error_btn: OnceCell::new(),
            spk_window: OnceCell::new(),
            spk_popup: OnceCell::new(),
            spk_field: OnceCell::new(),
            spk_result: OnceCell::new(),
            spk_ids: RefCell::new(Vec::new()),
            seg_window: OnceCell::new(),
            seg_popup: OnceCell::new(),
            seg_field: OnceCell::new(),
            seg_preview: OnceCell::new(),
            seg_excerpt: OnceCell::new(),
            seg_result: OnceCell::new(),
            cfg_asr_base: OnceCell::new(),
            cfg_asr_key: OnceCell::new(),
            cfg_asr_model: OnceCell::new(),
            cfg_llm_base: OnceCell::new(),
            cfg_llm_key: OnceCell::new(),
            cfg_llm_model: OnceCell::new(),
            cfg_proxy: OnceCell::new(),
            cfg_proxy_enabled: OnceCell::new(),
            cfg_data_root: OnceCell::new(),
            cfg_result: OnceCell::new(),
        }
    }

    fn target(&self) -> &AnyObject {
        unsafe { &*self.target_ptr.get() }
    }

    // ---------------- 界面搭建 ----------------

    fn build_ui(
        &self,
        mtm: MainThreadMarker,
        target: &AnyObject,
        win_del: &ProtocolObject<dyn NSWindowDelegate>,
    ) {
        self.target_ptr.set(target as *const AnyObject);

        let (win, root) = make_frosted_window(mtm, "会议转写", WIN_W, WIN_H, true);
        win.setContentMinSize(NSSize::new(MIN_W, MIN_H));
        win.setDelegate(Some(win_del));

        // ---- 头部 ----
        let badge = ShapeView::new(mtm, 8.0);
        badge.set_fill(Some(NSColor::systemIndigoColor()));
        root.addSubview(&badge);
        self.app_badge.set(badge.clone()).ok();

        let badge_icon = make_symbol_view(mtm, "mic.fill", 15.0, 0.3, &NSColor::whiteColor());
        badge_icon.setFrame(frame(7.5, 7.5, 15.0, 15.0, 30.0));
        badge.addSubview(&badge_icon);
        self.app_badge_icon.set(badge_icon).ok();

        let header_title = label(mtm, "会议转写", 15.0, 0.3, &NSColor::labelColor());
        root.addSubview(&header_title);
        self.header_title.set(header_title).ok();

        let import_btn = make_tool_button(mtm, "导入录音", "square.and.arrow.down", target, sel!(onImport:), true);
        import_btn.setToolTip(Some(&ns("选择本地录音文件并直接转写处理")));
        root.addSubview(&import_btn);
        self.import_btn.set(import_btn).ok();

        let audio_btn = make_tool_button(mtm, "", "waveform", target, sel!(onOpenAudio:), false);
        audio_btn.setToolTip(Some(&ns("用系统默认播放器打开原始录音")));
        root.addSubview(&audio_btn);
        self.audio_btn.set(audio_btn).ok();

        let export_btn = make_tool_button(mtm, "导出", "square.and.arrow.up", target, sel!(onExport:), false);
        export_btn.setToolTip(Some(&ns("导出 Markdown 成稿")));
        root.addSubview(&export_btn);
        self.export_btn.set(export_btn).ok();

        let settings_btn = make_tool_button(mtm, "", "gearshape", target, sel!(onSettings:), true);
        settings_btn.setToolTip(Some(&ns("设置")));
        root.addSubview(&settings_btn);
        self.settings_btn.set(settings_btn).ok();

        // ---- 会议信息卡 ----
        let id_card = make_card(mtm);
        root.addSubview(&id_card);
        self.id_card.set(id_card.clone()).ok();

        let eyebrow = label(mtm, "当前会议", 11.0, 0.23, &NSColor::secondaryLabelColor());
        id_card.addSubview(&eyebrow);
        self.eyebrow_field.set(eyebrow).ok();

        let title_field = label(mtm, "会议转写", 24.0, 0.3, &NSColor::labelColor());
        title_field.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        id_card.addSubview(&title_field);
        self.title_field.set(title_field).ok();

        let meta_field = label(mtm, "", 12.0, 0.0, &NSColor::secondaryLabelColor());
        meta_field.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        id_card.addSubview(&meta_field);
        self.meta_field.set(meta_field).ok();

        let recent_caption = label(mtm, "最近会议", 11.0, 0.0, &NSColor::secondaryLabelColor());
        id_card.addSubview(&recent_caption);
        self.recent_caption.set(recent_caption).ok();

        let recent = NSPopUpButton::new(mtm);
        recent.setToolTip(Some(&ns("最近会议")));
        unsafe {
            recent.setTarget(Some(target));
            recent.setAction(Some(sel!(onRecentChanged:)));
        }
        id_card.addSubview(&recent);
        self.recent_popup.set(recent).ok();

        let open_btn = make_tool_button(mtm, "打开目录", "folder", target, sel!(onOpenRecord:), false);
        open_btn.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, 0.0)));
        open_btn.setToolTip(Some(&ns("在访达中打开本次会议的工作目录")));
        id_card.addSubview(&open_btn);
        self.open_btn.set(open_btn).ok();

        // ---- 控制卡 ----
        let ctrl_card = make_card(mtm);
        root.addSubview(&ctrl_card);
        self.ctrl_card.set(ctrl_card.clone()).ok();

        let record_btn = RecordButton::new(mtm, target, sel!(onRecord:));
        ctrl_card.addSubview(&record_btn);
        self.record_btn.set(record_btn).ok();

        let record_caption = label(mtm, "开始录音", 12.0, 0.23, &NSColor::secondaryLabelColor());
        record_caption.setAlignment(NSTextAlignment::Center);
        ctrl_card.addSubview(&record_caption);
        self.record_caption.set(record_caption).ok();

        let status_dot = ShapeView::new(mtm, 4.0);
        status_dot.set_fill(Some(NSColor::secondaryLabelColor()));
        ctrl_card.addSubview(&status_dot);
        self.status_dot.set(status_dot).ok();

        let status_label = label(mtm, "就绪", 12.5, 0.3, &NSColor::secondaryLabelColor());
        ctrl_card.addSubview(&status_label);
        self.status_label.set(status_label).ok();

        let timer_field = label(mtm, "00:00:00", 30.0, 0.3, &NSColor::labelColor());
        timer_field.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(30.0, 0.3)));
        ctrl_card.addSubview(&timer_field);
        self.timer_field.set(timer_field).ok();

        let level_tip = "录音输入电平：显示内置麦克风当前采集的信号强度（0–100），仅用于确认麦克风正在拾音，不影响转写结果";
        let level_caption = label(mtm, "输入电平", 11.0, 0.0, &NSColor::secondaryLabelColor());
        level_caption.setToolTip(Some(&ns(level_tip)));
        ctrl_card.addSubview(&level_caption);
        self.level_caption.set(level_caption).ok();

        let level = LevelMeter::new(mtm);
        level.setToolTip(Some(&ns(level_tip)));
        ctrl_card.addSubview(&level);
        self.level.set(level).ok();

        let mic_hint = label(mtm, "", 11.0, 0.0, &NSColor::secondaryLabelColor());
        mic_hint.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        ctrl_card.addSubview(&mic_hint);
        self.mic_hint.set(mic_hint).ok();

        let progress = NSProgressIndicator::new(mtm);
        progress.setIndeterminate(true);
        progress.setStyle(NSProgressIndicatorStyle::Bar);
        progress.setControlSize(NSControlSize::Small);
        progress.setDisplayedWhenStopped(false);
        progress.setHidden(true);
        ctrl_card.addSubview(&progress);
        self.progress.set(progress).ok();

        let stage_field = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        stage_field.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, 0.0)));
        stage_field.setTextColor(Some(&NSColor::secondaryLabelColor()));
        stage_field.setHidden(true);
        ctrl_card.addSubview(&stage_field);
        self.stage_field.set(stage_field).ok();

        // ---- 转写卡片 ----
        let trans_card = make_card(mtm);
        root.addSubview(&trans_card);
        self.trans_card.set(trans_card.clone()).ok();

        let trans_title = label(mtm, "转写内容", 14.0, 0.3, &NSColor::labelColor());
        trans_card.addSubview(&trans_title);
        self.trans_title.set(trans_title).ok();

        let trans_sub = label(mtm, "", 11.5, 0.0, &NSColor::secondaryLabelColor());
        trans_sub.setAlignment(NSTextAlignment::Right);
        trans_card.addSubview(&trans_sub);
        self.trans_sub.set(trans_sub).ok();

        let hairline = ShapeView::new(mtm, 0.0);
        hairline.set_fill_alpha(Some(NSColor::separatorColor()), 0.5);
        trans_card.addSubview(&hairline);
        self.hairline.set(hairline).ok();

        let stream_scroll = NSScrollView::new(mtm);
        stream_scroll.setBorderType(NSBorderType::NoBorder);
        stream_scroll.setHasVerticalScroller(true);
        stream_scroll.setScrollerStyle(NSScrollerStyle::Overlay);
        stream_scroll.setAutohidesScrollers(true);
        stream_scroll.setDrawsBackground(false);
        trans_card.addSubview(&stream_scroll);
        self.stream_scroll.set(stream_scroll.clone()).ok();

        let stream = StreamView::new(mtm, target as *const AnyObject);
        stream.setToolTip(Some(&ns(
            "点击说话人名称可从下拉列表修改本段说话人；也可双击任意一条发言",
        )));
        // 链接样式交给文本自身的属性（说话人保持正文色、下拉提示符保持次要色）
        let empty_link_attrs = NSDictionary::<NSAttributedStringKey, AnyObject>::new();
        unsafe {
            stream.setLinkTextAttributes(Some(&empty_link_attrs));
            let text_del: &Delegate = &*(target as *const AnyObject as *const Delegate);
            stream.setDelegate(Some(ProtocolObject::from_ref(text_del)));
        }
        stream.setEditable(false);
        stream.setSelectable(true);
        stream.setRichText(true);
        stream.setDrawsBackground(false);
        stream.setUsesFontPanel(false);
        stream.setTextContainerInset(NSSize::new(4.0, 10.0));
        stream.setVerticallyResizable(true);
        stream.setHorizontallyResizable(false);
        stream.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        stream_scroll.setDocumentView(Some(&stream));
        self.stream.set(stream).ok();

        let empty_icon = make_symbol_view(mtm, "waveform.circle", 48.0, 0.0, &NSColor::tertiaryLabelColor());
        trans_card.addSubview(&empty_icon);
        self.empty_icon.set(empty_icon).ok();

        let empty_title = label(mtm, "还没有会议记录", 17.0, 0.3, &NSColor::secondaryLabelColor());
        empty_title.setAlignment(NSTextAlignment::Center);
        trans_card.addSubview(&empty_title);
        self.empty_title.set(empty_title).ok();

        let empty_hint = NSTextField::wrappingLabelWithString(
            &ns("点击「开始录音」录制一场会议，或点击右上角「导入录音」转写已有的音频文件。"),
            mtm,
        );
        empty_hint.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, 0.0)));
        empty_hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
        empty_hint.setAlignment(NSTextAlignment::Center);
        trans_card.addSubview(&empty_hint);
        self.empty_hint.set(empty_hint).ok();

        // ---- 说话人条 ----
        let speaker_card = make_card(mtm);
        root.addSubview(&speaker_card);
        self.speaker_card.set(speaker_card.clone()).ok();

        let speaker_icon = make_symbol_view(mtm, "person.2.fill", 15.0, 0.3, &NSColor::systemIndigoColor());
        speaker_card.addSubview(&speaker_icon);
        self.speaker_icon.set(speaker_icon).ok();

        let speaker_caption = label(mtm, "本场说话人", 11.0, 0.0, &NSColor::secondaryLabelColor());
        speaker_card.addSubview(&speaker_caption);
        self.speaker_caption.set(speaker_caption).ok();

        let speaker_label = label(mtm, "—", 13.0, 0.23, &NSColor::labelColor());
        speaker_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        speaker_card.addSubview(&speaker_label);
        self.speaker_label.set(speaker_label).ok();

        let speaker_btn = make_tool_button(mtm, "修改说话人…", "pencil", target, sel!(onEditSpeakers:), false);
        speaker_btn.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, 0.0)));
        speaker_btn.setToolTip(Some(&ns("修改说话人显示名称（录音中与录音后均可）")));
        speaker_card.addSubview(&speaker_btn);
        self.speaker_btn.set(speaker_btn).ok();

        // ---- 错误浮层（最后添加，叠在转写卡片顶部） ----
        let error_card = ShapeView::new(mtm, 14.0);
        error_card.set_fill_alpha(Some(NSColor::systemRedColor()), 0.10);
        error_card.set_border_alpha(Some(NSColor::systemRedColor()), 0.35, 1.0);
        error_card.setHidden(true);
        root.addSubview(&error_card);
        self.error_card.set(error_card.clone()).ok();

        let error_icon = make_symbol_view(mtm, "exclamationmark.triangle.fill", 15.0, 0.3, &NSColor::systemRedColor());
        error_icon.setHidden(true);
        error_card.addSubview(&error_icon);
        self.error_icon.set(error_icon).ok();

        let error_label = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        error_label.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
        error_label.setTextColor(Some(&NSColor::labelColor()));
        error_label.setHidden(true);
        error_card.addSubview(&error_label);
        self.error_label.set(error_label).ok();

        let error_btn = make_button(mtm, "重试", target, sel!(onRetry:), true);
        error_btn.setHidden(true);
        error_card.addSubview(&error_btn);
        self.error_btn.set(error_btn).ok();

        self.window.set(win.clone()).ok();
        win.makeKeyAndOrderFront(None);

        // 菜单栏状态项
        let status_bar = NSStatusBar::systemStatusBar();
        let item = status_bar.statusItemWithLength(-1.0);
        if let Some(btn) = item.button(mtm) {
            btn.setImage(Some(&ms_graphic()));
            btn.setToolTip(Some(&ns("会议转写")));
            unsafe {
                btn.setTarget(Some(target));
                btn.setAction(Some(sel!(showWindow:)));
            }
        }
        let menu = NSMenu::new(mtm);
        let open_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns("打开窗口"),
                Some(sel!(showWindow:)),
                &ns(""),
            )
        };
        let stop_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns("开始 / 停止录音"),
                Some(sel!(onRecord:)),
                &ns(""),
            )
        };
        let quit_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns("退出会议转写"),
                Some(sel!(quitApp:)),
                &ns(""),
            )
        };
        unsafe {
            open_item.setTarget(Some(target));
            stop_item.setTarget(Some(target));
            quit_item.setTarget(Some(target));
        }
        menu.addItem(&open_item);
        menu.addItem(&stop_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&quit_item);
        item.setMenu(Some(&menu));
        self.status_item.set(item).ok();

        // 0.2 秒心跳
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                0.2,
                target,
                sel!(onTick:),
                None,
                true,
            )
        };
        self.timer.set(timer).ok();

        self.layout();

        // 初始数据：最近会议
        let names = self.scan_recent();
        self.populate_recent(&names);
        if let Some(first) = names.first() {
            self.load_meeting(&first.clone());
        } else {
            self.show_empty_state(true);
        }
        self.apply_phase();
    }

    // ---------------- 布局（窗口缩放时重算） ----------------

    fn layout(&self) {
        let Some(win) = self.window.get() else {
            return;
        };
        let Some(root) = win.contentView() else {
            return;
        };
        let bounds = root.bounds();
        let w = bounds.size.width;
        let h = bounds.size.height;

        // 头部
        if let Some(v) = self.app_badge.get() {
            v.setFrame(frame(88.0, 17.0, 30.0, 30.0, h));
        }
        if let Some(v) = self.header_title.get() {
            v.setFrame(frame(128.0, 21.0, 140.0, 22.0, h));
        }
        let header_y = 16.0;
        let mut x = w - MARGIN;
        if let Some(b) = self.settings_btn.get() {
            x -= 32.0;
            b.setFrame(frame(x, header_y, 32.0, 32.0, h));
        }
        if let Some(b) = self.export_btn.get() {
            x -= 8.0 + 94.0;
            b.setFrame(frame(x, header_y, 94.0, 32.0, h));
        }
        if let Some(b) = self.audio_btn.get() {
            x -= 8.0 + 34.0;
            b.setFrame(frame(x, header_y, 34.0, 32.0, h));
        }
        if let Some(b) = self.import_btn.get() {
            x -= 8.0 + 110.0;
            b.setFrame(frame(x, header_y, 110.0, 32.0, h));
        }

        // 会议信息卡 + 控制卡
        let deck_y = 64.0;
        let deck_h = 152.0;
        let ctrl_w = 376.0;
        let id_w = (w - MARGIN * 2.0 - GAP - ctrl_w).max(480.0);
        let ctrl_x = MARGIN + id_w + GAP;
        if let Some(c) = self.id_card.get() {
            c.setFrame(frame(MARGIN, deck_y, id_w, deck_h, h));
            if let Some(v) = self.eyebrow_field.get() {
                v.setFrame(frame(20.0, 18.0, id_w - 40.0, 15.0, deck_h));
            }
            if let Some(v) = self.title_field.get() {
                v.setFrame(frame(20.0, 35.0, id_w - 40.0, 32.0, deck_h));
            }
            if let Some(v) = self.meta_field.get() {
                v.setFrame(frame(20.0, 71.0, id_w - 40.0, 18.0, deck_h));
            }
            if let Some(v) = self.recent_caption.get() {
                v.setFrame(frame(20.0, 108.0, 60.0, 16.0, deck_h));
            }
            if let Some(v) = self.recent_popup.get() {
                v.setFrame(frame(84.0, 101.0, 250.0, 28.0, deck_h));
            }
            if let Some(v) = self.open_btn.get() {
                v.setFrame(frame(id_w - 20.0 - 124.0, 100.0, 124.0, 30.0, deck_h));
            }
        }
        if let Some(c) = self.ctrl_card.get() {
            c.setFrame(frame(ctrl_x, deck_y, ctrl_w, deck_h, h));
            if let Some(v) = self.record_btn.get() {
                v.setFrame(frame(24.0, 30.0, 68.0, 68.0, deck_h));
            }
            if let Some(v) = self.record_caption.get() {
                v.setFrame(frame(4.0, 108.0, 108.0, 16.0, deck_h));
            }
            if let Some(v) = self.status_dot.get() {
                v.setFrame(frame(124.0, 27.0, 8.0, 8.0, deck_h));
            }
            if let Some(v) = self.status_label.get() {
                v.setFrame(frame(138.0, 21.0, ctrl_w - 138.0 - 16.0, 18.0, deck_h));
            }
            if let Some(v) = self.timer_field.get() {
                v.setFrame(frame(124.0, 42.0, ctrl_w - 124.0 - 16.0, 40.0, deck_h));
            }
            if let Some(v) = self.level_caption.get() {
                v.setFrame(frame(124.0, 96.0, 120.0, 15.0, deck_h));
            }
            if let Some(v) = self.level.get() {
                v.setFrame(frame(124.0, 114.0, ctrl_w - 124.0 - 22.0, 8.0, deck_h));
            }
            if let Some(v) = self.mic_hint.get() {
                v.setFrame(frame(124.0, 127.0, ctrl_w - 124.0 - 22.0, 16.0, deck_h));
            }
            if let Some(v) = self.progress.get() {
                v.setFrame(frame(124.0, 110.0, ctrl_w - 124.0 - 22.0, 8.0, deck_h));
            }
            if let Some(v) = self.stage_field.get() {
                v.setFrame(frame(124.0, 120.0, ctrl_w - 124.0 - 22.0, 28.0, deck_h));
            }
        }

        // 转写卡片（错误提示出现时，在其上方让出一条横幅带，避免叠住标题与正文）
        let err_shown = self
            .error_card
            .get()
            .map(|c| !c.isHidden())
            .unwrap_or(false);
        let banner_band = if err_shown { 56.0 + GAP } else { 0.0 };
        let trans_y = deck_y + deck_h + GAP + banner_band;
        let spk_h = 56.0;
        let spk_y = h - MARGIN - spk_h;
        let trans_h = (spk_y - GAP - trans_y).max(120.0);
        let card_w = (w - MARGIN * 2.0).max(400.0);
        if let Some(c) = self.trans_card.get() {
            c.setFrame(frame(MARGIN, trans_y, card_w, trans_h, h));
            if let Some(v) = self.trans_title.get() {
                v.setFrame(frame(22.0, 15.0, 200.0, 20.0, trans_h));
            }
            if let Some(v) = self.trans_sub.get() {
                v.setFrame(frame(card_w - 22.0 - 240.0, 17.0, 240.0, 16.0, trans_h));
            }
            if let Some(v) = self.hairline.get() {
                v.setFrame(frame(0.0, 46.0, card_w, 1.0, trans_h));
            }
            let scroll_w = (card_w - 20.0).max(100.0);
            let scroll_h = (trans_h - 47.0 - 8.0).max(40.0);
            if let Some(v) = self.stream_scroll.get() {
                v.setFrame(frame(10.0, 47.0, scroll_w, scroll_h, trans_h));
            }
            if let Some(tv) = self.stream.get() {
                let cur = tv.frame();
                let th = cur.size.height.max(scroll_h);
                tv.setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(scroll_w, th),
                ));
            }
            let cy = 47.0 + scroll_h / 2.0;
            if let Some(v) = self.empty_icon.get() {
                v.setFrame(frame((card_w - 48.0) / 2.0, cy - 70.0, 48.0, 48.0, trans_h));
            }
            if let Some(v) = self.empty_title.get() {
                v.setFrame(frame(40.0, cy - 6.0, card_w - 80.0, 24.0, trans_h));
            }
            if let Some(v) = self.empty_hint.get() {
                v.setFrame(frame(60.0, cy + 24.0, card_w - 120.0, 38.0, trans_h));
            }
        }

        // 说话人条
        if let Some(c) = self.speaker_card.get() {
            c.setFrame(frame(MARGIN, spk_y, card_w, spk_h, h));
            if let Some(v) = self.speaker_icon.get() {
                v.setFrame(frame(22.0, 20.0, 16.0, 16.0, spk_h));
            }
            if let Some(v) = self.speaker_caption.get() {
                v.setFrame(frame(46.0, 10.0, 140.0, 15.0, spk_h));
            }
            if let Some(v) = self.speaker_label.get() {
                v.setFrame(frame(46.0, 26.0, (card_w - 46.0 - 150.0).max(120.0), 18.0, spk_h));
            }
            if let Some(v) = self.speaker_btn.get() {
                v.setFrame(frame(card_w - 20.0 - 124.0, 13.0, 124.0, 30.0, spk_h));
            }
        }

        // 错误横幅（位于控制卡与转写卡片之间）
        if let Some(c) = self.error_card.get() {
            c.setFrame(frame(MARGIN, deck_y + deck_h + GAP, card_w, 56.0, h));
            if let Some(v) = self.error_icon.get() {
                v.setFrame(frame(18.0, 20.0, 16.0, 16.0, 56.0));
            }
            if let Some(v) = self.error_label.get() {
                v.setFrame(frame(44.0, 9.0, (card_w - 44.0 - 20.0 - 122.0).max(120.0), 38.0, 56.0));
            }
            if let Some(v) = self.error_btn.get() {
                v.setFrame(frame(card_w - 16.0 - 110.0, 14.0, 110.0, 28.0, 56.0));
            }
        }
    }

    // ---------------- 最近会议 ----------------

    fn scan_recent(&self) -> Vec<String> {
        let root = self.cfg.borrow().data_root_path();
        let mut items: Vec<(String, std::time::SystemTime)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&root) {
            for ent in rd.flatten() {
                let p = ent.path();
                if !p.is_dir() {
                    continue;
                }
                let name = ent.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let has_audio = Workspace::new(&root, &name).any_audio_path().is_some();
                let has = p.join("会议记录.md").exists()
                    || has_audio
                    || p.join("中间文件").exists()
                    || Self::dir_has_displayable(&p);
                if !has {
                    continue;
                }
                let t = ent
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                items.push((name, t));
            }
        }
        items.sort_by(|a, b| b.1.cmp(&a.1));
        items.into_iter().map(|x| x.0).collect()
    }

    /// 归档目录里是否含有可展示的产物（Markdown 或音频）。
    fn dir_has_displayable(dir: &std::path::Path) -> bool {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return false;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let Some(ext) = p.extension().map(|e| e.to_string_lossy().to_lowercase()) else {
                continue;
            };
            if matches!(
                ext.as_str(),
                "md" | "m4a" | "mp3" | "mp4" | "wav" | "aiff" | "aif" | "caf" | "aac" | "mov"
            ) {
                return true;
            }
        }
        false
    }

    /// 在归档目录中挑一份可展示的 Markdown（优先逐字稿/纪要，跳过 README）。
    fn find_display_md(dir: &std::path::Path) -> Option<PathBuf> {
        let rd = std::fs::read_dir(dir).ok()?;
        let mut cands: Vec<PathBuf> = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if ext == "md"
                && !p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase().starts_with("readme"))
                    .unwrap_or(false)
            {
                cands.push(p);
            }
        }
        if cands.is_empty() {
            return None;
        }
        cands.sort_by_key(|p| {
            let n = p
                .file_name()
                .map(|x| x.to_string_lossy().to_string())
                .unwrap_or_default();
            if n == "会议记录.md" {
                0
            } else if n.starts_with("逐字稿") {
                1
            } else if n.contains("纪要") {
                2
            } else {
                3
            }
        });
        cands.into_iter().next()
    }

    /// 在没有管线中间文件的历史会议里直接改写展示用 Markdown 的说话人名。
    /// 支持妙记逐字稿（`**名字** \`时间\``）与管线成稿（`- **时间** 名字：`）两种行格式。
    fn rename_speaker_in_markdown(
        path: &std::path::Path,
        old: &str,
        new: &str,
    ) -> Result<usize, String> {
        let md = std::fs::read_to_string(path).map_err(|e| format!("读取成稿失败：{e}"))?;
        let bold_old = format!("**{old}**");
        let bold_new = format!("**{new}**");
        let needle_b = format!("** {old}：");
        let repl_b = format!("** {new}：");
        let mut out = String::with_capacity(md.len());
        let mut lines_changed = 0usize;
        for line in md.split_inclusive('\n') {
            let t = line.trim_start();
            let mut l = line.to_string();
            let mut changed = false;
            if t.starts_with("**") && l.contains(&bold_old) {
                l = l.replace(&bold_old, &bold_new);
                changed = true;
            }
            if t.starts_with("- **") && l.contains(&needle_b) {
                l = l.replace(&needle_b, &repl_b);
                changed = true;
            }
            if changed {
                lines_changed += 1;
            }
            out.push_str(&l);
        }
        if lines_changed > 0 {
            std::fs::write(path, out).map_err(|e| format!("写入成稿失败：{e}"))?;
        }
        Ok(lines_changed)
    }

    fn populate_recent(&self, names: &[String]) {
        self.recent_names.replace(names.to_vec());
        if let Some(pop) = self.recent_popup.get() {
            pop.removeAllItems();
            if names.is_empty() {
                pop.addItemWithTitle(&ns("暂无历史会议"));
                pop.setEnabled(false);
            } else {
                for n in names {
                    pop.addItemWithTitle(&ns(n));
                }
                pop.selectItemAtIndex(0);
                pop.setEnabled(true);
            }
        }
    }

    fn on_recent_changed(&self) {
        if matches!(
            &*self.phase.borrow(),
            Phase::Recording | Phase::Finishing { .. } | Phase::RequestingPermission
        ) {
            return;
        }
        let idx = self
            .recent_popup
            .get()
            .map(|p| p.indexOfSelectedItem())
            .unwrap_or(0);
        let names = self.recent_names.borrow().clone();
        if idx >= 0 && (idx as usize) < names.len() {
            let name = names[idx as usize].clone();
            self.load_meeting(&name);
        }
    }

    fn load_meeting(&self, name: &str) {
        let cfg = self.cfg.borrow().clone();
        let ws = Workspace::new(&cfg.data_root_path(), name);
        self.ws.replace(Some(ws.clone()));
        if let Some(tf) = self.title_field.get() {
            tf.setStringValue(&ns(name));
        }
        let md = if ws.md_path().exists() {
            Some(ws.md_path())
        } else {
            Self::find_display_md(&ws.root)
        };
        if let Some(md) = md {
            match std::fs::read_to_string(&md) {
                Ok(text) => {
                    self.set_stream_text(&text);
                    self.scroll_stream_to_top();
                }
                Err(e) => self.set_stream_text(&format!("读取成稿失败：{e}")),
            }
        } else {
            self.set_stream_text("此会议尚无成稿。\n");
        }
        self.refresh_meeting_meta(&ws);
        self.update_speaker_bar_from_ws(&ws);
        if let Ok(r) = self.find_duration(&ws) {
            if let Some(tf) = self.timer_field.get() {
                tf.setStringValue(&ns(&segment::fmt_time(r)));
            }
        }
        *self.phase.borrow_mut() = Phase::Idle;
        self.apply_phase();
    }

    /// 会议总时长：优先用 16 kHz 单声道 PCM 的实际长度（= 录音总时长），
    /// 缺失时退回终稿语音段的最大结束时间（仅覆盖有语音的部分）。
    fn meeting_duration(ws: &Workspace) -> Option<f64> {
        if let Ok(md) = std::fs::metadata(ws.pcm_path()) {
            if md.len() > 0 {
                return Some(md.len() as f64 / (16000.0 * 4.0));
            }
        }
        let p = ws.inter_dir().join("07-终稿语音段.json");
        let text = std::fs::read_to_string(p).ok()?;
        let segs: Vec<segment::Segment> = serde_json::from_str(&text).ok()?;
        Some(segs.iter().map(|s| s.end).fold(0.0f64, f64::max))
    }

    fn find_duration(&self, ws: &Workspace) -> Result<f64, ()> {
        Self::meeting_duration(ws).ok_or(())
    }

    fn refresh_meeting_meta(&self, ws: &Workspace) {
        if let Some(mf) = self.meta_field.get() {
            let mut parts: Vec<String> = vec![format!("存储位置：{}", ws.root.display())];
            let seg_path = ws.inter_dir().join("07-终稿语音段.json");
            if let Ok(text) = std::fs::read_to_string(&seg_path) {
                if let Ok(segs) = serde_json::from_str::<Vec<segment::Segment>>(&text) {
                    let mut spk: Vec<String> = Vec::new();
                    for s in &segs {
                        if !spk.contains(&s.speaker) {
                            spk.push(s.speaker.clone());
                        }
                    }
                    let dur = Self::meeting_duration(ws)
                        .unwrap_or_else(|| segs.iter().map(|s| s.end).fold(0.0f64, f64::max));
                    parts.push(format!(
                        "{} 段 · {} 位说话人 · {}",
                        segs.len(),
                        spk.len(),
                        segment::fmt_time(dur)
                    ));
                }
            } else if ws.any_audio_path().is_some() {
                parts.push("已有原始录音".into());
            }
            mf.setStringValue(&ns(&parts.join(" · ")));
        }
    }

    fn update_speaker_bar_from_ws(&self, ws: &Workspace) {
        let seg_path = ws.inter_dir().join("07-终稿语音段.json");
        let mut spk: Vec<String> = Vec::new();
        if let Ok(text) = std::fs::read_to_string(&seg_path) {
            if let Ok(segs) = serde_json::from_str::<Vec<segment::Segment>>(&text) {
                for s in &segs {
                    if !s.speaker.is_empty() && !spk.contains(&s.speaker) {
                        spk.push(s.speaker.clone());
                    }
                }
            }
        }
        if spk.is_empty() {
            let md_path = if ws.md_path().exists() {
                Some(ws.md_path())
            } else {
                Self::find_display_md(&ws.root)
            };
            if let Some(p) = md_path {
                if let Ok(text) = std::fs::read_to_string(p) {
                    for (name, _) in md_speaker_counts(&text) {
                        spk.push(name);
                    }
                }
            }
        }
        if let Some(sl) = self.speaker_label.get() {
            if spk.is_empty() {
                sl.setStringValue(&ns("—"));
            } else {
                sl.setStringValue(&ns(&spk.join("、")));
            }
        }
    }

    // ---------------- 空状态与发言流 ----------------

    fn show_empty_state(&self, show: bool) {
        self.empty_visible.set(show);
        if let Some(v) = self.empty_icon.get() {
            v.setHidden(!show);
        }
        if let Some(v) = self.empty_title.get() {
            v.setHidden(!show);
        }
        if let Some(v) = self.empty_hint.get() {
            v.setHidden(!show);
        }
        if let Some(v) = self.stream_scroll.get() {
            v.setHidden(show);
        }
    }

    fn append_live_lines(&self, lines: &[LiveLine]) {
        if lines.is_empty() {
            return;
        }
        self.stream_live.borrow_mut().extend_from_slice(lines);
        if let Some(tv) = self.stream.get() {
            if let Some(storage) = unsafe { tv.textStorage() } {
                let attr = render_live_lines(lines);
                storage.appendAttributedString(&attr);
            }
            self.scroll_stream_to_bottom();
        }
    }

    fn set_stream_text(&self, text: &str) {
        *self.stream_md.borrow_mut() = Some(text.to_string());
        self.stream_live.borrow_mut().clear();
        self.show_empty_state(false);
        if let Some(tv) = self.stream.get() {
            if let Some(storage) = unsafe { tv.textStorage() } {
                let (attr, ranges) = render_markdown(text);
                storage.setAttributedString(&attr);
                *self.seg_ranges.borrow_mut() = ranges;
            }
            self.scroll_stream_to_bottom();
        }
    }

    /// 只替换单条发言的富文本区间，不重设整段文本，从而不触动滚动位置。
    fn replace_segment_in_place(&self, new_md: &str, seg_ord: usize) -> bool {
        let Some(tv) = self.stream.get() else {
            return false;
        };
        let Some(storage) = (unsafe { tv.textStorage() }) else {
            return false;
        };
        let old_ranges = self.seg_ranges.borrow().clone();
        let Some(old_r) = old_ranges.get(seg_ord).cloned() else {
            return false;
        };
        let (new_attr, new_ranges) = render_markdown(new_md);
        let Some(new_r) = new_ranges.get(seg_ord).cloned() else {
            return false;
        };
        let storage_len = storage.length();
        if old_r.start >= old_r.end || old_r.end > storage_len || new_r.start >= new_r.end {
            return false;
        }
        let old_len = old_r.end - old_r.start;
        let new_len = new_r.end - new_r.start;
        let new_seg = new_attr.attributedSubstringFromRange(NSRange::new(new_r.start, new_len));
        storage.replaceCharactersInRange_withAttributedString(
            NSRange::new(old_r.start, old_len),
            &new_seg,
        );
        *self.seg_ranges.borrow_mut() = new_ranges;
        *self.stream_md.borrow_mut() = Some(new_md.to_string());
        self.stream_live.borrow_mut().clear();
        true
    }

    /// 原地刷新成稿内容但保持当前滚动位置（用于单段改说话人等就地编辑）。
    fn set_stream_text_keep_scroll(&self, text: &str, origin: NSPoint) {
        *self.stream_md.borrow_mut() = Some(text.to_string());
        self.stream_live.borrow_mut().clear();
        self.show_empty_state(false);
        if let Some(tv) = self.stream.get() {
            if let Some(storage) = unsafe { tv.textStorage() } {
                let (attr, ranges) = render_markdown(text);
                storage.setAttributedString(&attr);
                *self.seg_ranges.borrow_mut() = ranges;
            }
            // 不调用 scrollRangeToVisible（它会异步把视图滚到底部），直接恢复原可见位置
            if let Some(sv) = self.stream_scroll.get() {
                let clip = sv.contentView();
                clip.scrollPoint(origin);
            }
        }
    }

    fn clear_stream(&self) {
        *self.stream_md.borrow_mut() = None;
        self.stream_live.borrow_mut().clear();
        self.seg_ranges.borrow_mut().clear();
        self.show_empty_state(false);
        if let Some(tv) = self.stream.get() {
            if let Some(storage) = unsafe { tv.textStorage() } {
                storage.setAttributedString(&NSMutableAttributedString::initWithString(
                    NSMutableAttributedString::alloc(),
                    &ns(""),
                ));
            }
        }
    }

    /// 系统深浅色切换后，富文本里的语义色已按旧外观固化，需按新外观重排一次。
    fn refresh_stream_colors(&self) {
        let md = self.stream_md.borrow().clone();
        let live = self.stream_live.borrow().clone();
        if md.is_none() && live.is_empty() {
            return;
        }
        if let Some(tv) = self.stream.get() {
            let mut keep_bottom = true;
            let origin = self
                .stream_scroll
                .get()
                .map(|sv| sv.contentView().bounds().origin.clone());
            if let Some(storage) = unsafe { tv.textStorage() } {
                let attr = if let Some(text) = md {
                    keep_bottom = false;
                    let (a, ranges) = render_markdown(&text);
                    *self.seg_ranges.borrow_mut() = ranges;
                    a
                } else {
                    self.seg_ranges.borrow_mut().clear();
                    render_live_lines(&live)
                };
                storage.setAttributedString(&attr);
            }
            if let (Some(sv), Some(origin)) = (self.stream_scroll.get(), origin) {
                if keep_bottom {
                    self.scroll_stream_to_bottom();
                } else {
                    sv.contentView().scrollPoint(origin);
                }
            }
            tv.setNeedsDisplay(true);
        }
    }

    fn scroll_stream_to_top(&self) {
        if let Some(tv) = self.stream.get() {
            tv.scrollRangeToVisible(NSRange::new(0, 0));
        }
    }

    fn scroll_stream_to_bottom(&self) {
        if let Some(tv) = self.stream.get() {
            if let Some(storage) = unsafe { tv.textStorage() } {
                let len = storage.length();
                tv.scrollRangeToVisible(NSRange::new(len, 0));
            }
        }
    }

    // ---------------- 状态渲染 ----------------

    fn apply_phase(&self) {
        let phase = self.phase.borrow();
        let (status, color, rec_title, rec_enabled, rec_mode, busy): (
            &str,
            Retained<NSColor>,
            &str,
            bool,
            u8,
            bool,
        ) = match &*phase {
            Phase::Idle => (
                "就绪",
                NSColor::secondaryLabelColor(),
                "开始录音",
                true,
                0,
                false,
            ),
            Phase::RequestingPermission => (
                "等待麦克风授权…",
                NSColor::systemOrangeColor(),
                "等待授权…",
                false,
                2,
                true,
            ),
            Phase::Recording => (
                "录音中",
                NSColor::systemRedColor(),
                "停止录音",
                true,
                1,
                false,
            ),
            Phase::Finishing { .. } => (
                "处理中…",
                NSColor::systemOrangeColor(),
                "处理中…",
                false,
                2,
                true,
            ),
            Phase::Done(_) => (
                "已完成",
                NSColor::systemGreenColor(),
                "开始录音",
                true,
                0,
                false,
            ),
            Phase::UploadFailed { .. } => (
                "上传失败",
                NSColor::systemRedColor(),
                "开始录音",
                false,
                2,
                false,
            ),
            Phase::AuthOrQuota { .. } => (
                "鉴权或额度错误",
                NSColor::systemRedColor(),
                "开始录音",
                false,
                2,
                false,
            ),
            Phase::PermissionDenied { .. } => (
                "权限被拒",
                NSColor::systemRedColor(),
                "开始录音",
                false,
                2,
                false,
            ),
            Phase::Failed { .. } => (
                "处理失败",
                NSColor::systemRedColor(),
                "开始录音",
                false,
                2,
                false,
            ),
        };

        if let Some(l) = self.status_label.get() {
            l.setStringValue(&ns(status));
            l.setTextColor(Some(&color));
        }
        if let Some(d) = self.status_dot.get() {
            d.set_fill(Some(color.clone()));
        }
        if let Some(b) = self.record_btn.get() {
            b.setEnabled(rec_enabled);
            b.set_mode(rec_mode);
        }
        if let Some(c) = self.record_caption.get() {
            c.setStringValue(&ns(rec_title));
            let cap_color = if rec_mode == 1 {
                NSColor::systemRedColor()
            } else {
                NSColor::secondaryLabelColor()
            };
            c.setTextColor(Some(&cap_color));
        }
        if let Some(p) = self.progress.get() {
            if busy {
                p.setHidden(false);
                unsafe {
                    p.startAnimation(None);
                }
            } else {
                unsafe {
                    p.stopAnimation(None);
                }
                p.setHidden(true);
            }
        }
        if let Some(sf) = self.stage_field.get() {
            match &*phase {
                Phase::Finishing { stage } => {
                    sf.setStringValue(&ns(stage));
                    sf.setHidden(false);
                }
                Phase::RequestingPermission => {
                    sf.setStringValue(&ns("请在弹出的系统对话框中允许本应用使用麦克风。"));
                    sf.setHidden(false);
                }
                _ => sf.setHidden(true),
            }
        }
        let show_level = !busy;
        if let Some(l) = self.level.get() {
            l.setHidden(!show_level);
        }
        if let Some(l) = self.level_caption.get() {
            l.setHidden(!show_level);
        }
        if let Some(m) = self.mic_hint.get() {
            m.setHidden(busy);
            if !busy {
                match &*phase {
                    Phase::Recording => {
                        m.setStringValue(&ns("正在拾音 · 16 kHz 单声道 · 逐段转写"))
                    }
                    _ => m.setStringValue(&ns("内置麦克风 · 16 kHz 单声道 · 自动复核")),
                }
            }
        }

        // 错误浮层：状态错误优先，其次录音器运行时错误
        let active_stage = matches!(
            &*phase,
            Phase::Recording | Phase::Finishing { .. } | Phase::RequestingPermission
        );
        let (err_text, btn_title): (Option<String>, &str) = match &*phase {
            Phase::UploadFailed { message } => (
                Some(format!(
                    "上传失败：{message}。已成功的批次已保存；请检查网络或稍后点击「重试」续传。"
                )),
                "重试",
            ),
            Phase::AuthOrQuota { kind, message } => (
                Some(format!(
                    "{kind}：{message}。请在设置中检查密钥与账户额度，修正后点击「重试」。"
                )),
                "重试",
            ),
            Phase::PermissionDenied { message } => (
                Some(format!(
                    "{message} 请在系统设置中为本应用勾选麦克风权限后重试。"
                )),
                "打开系统设置",
            ),
            Phase::Failed { message } => (Some(format!("处理失败：{message}")), "关闭提示"),
            _ => {
                let live = self.live_error.borrow().clone();
                match live {
                    Some(e) => (Some(format!("录音器提示：{e}")), "关闭提示"),
                    None => (None, ""),
                }
            }
        };
        if let Some(card) = self.error_card.get() {
            card.setHidden(err_text.is_none());
        }
        if let Some(ic) = self.error_icon.get() {
            ic.setHidden(err_text.is_none());
        }
        if let Some(l) = self.error_label.get() {
            match &err_text {
                Some(t) => {
                    l.setStringValue(&ns(t));
                    l.setHidden(false);
                }
                None => l.setHidden(true),
            }
        }
        if let Some(b) = self.error_btn.get() {
            match &err_text {
                Some(_) => {
                    b.setTitle(&ns(btn_title));
                    b.setHidden(false);
                }
                None => b.setHidden(true),
            }
        }

        // 操作按钮可用性
        let has_ws = self.ws.borrow().is_some();
        let audio_ok = self
            .ws
            .borrow()
            .as_ref()
            .map(|w| w.any_audio_path().is_some())
            .unwrap_or(false);
        let md_ok = self
            .ws
            .borrow()
            .as_ref()
            .map(|w| w.md_path().exists())
            .unwrap_or(false);
        let interactive = !matches!(
            &*phase,
            Phase::Recording | Phase::Finishing { .. } | Phase::RequestingPermission
        );
        if let Some(b) = self.import_btn.get() {
            b.setEnabled(interactive);
        }
        if let Some(b) = self.open_btn.get() {
            b.setEnabled(has_ws && interactive);
        }
        if let Some(b) = self.audio_btn.get() {
            b.setEnabled(audio_ok && interactive);
        }
        if let Some(b) = self.export_btn.get() {
            b.setEnabled(md_ok && interactive && !active_stage);
        }
        if let Some(p) = self.recent_popup.get() {
            p.setEnabled(interactive && !self.recent_names.borrow().is_empty());
        }
        if let Some(b) = self.speaker_btn.get() {
            b.setEnabled(
                matches!(&*phase, Phase::Recording)
                    || (interactive && self.current_has_editable_speakers()),
            );
        }

        // 转写卡片副标题
        if let Some(ts) = self.trans_sub.get() {
            let sub = match &*phase {
                Phase::Recording => "实时转写中",
                Phase::Finishing { .. } => "正在整理成稿",
                Phase::Done(_) => "已成稿 · 点击说话人名字可改本段",
                _ => {
                    if md_ok {
                        "已成稿 · 点击说话人名字可改本段"
                    } else {
                        ""
                    }
                }
            };
            ts.setStringValue(&ns(sub));
        }
        self.layout();
    }

    // ---------------- 录音 ----------------

    /// 录音/导入期间的临时暂存根目录：结束并成稿后才归档进正式工作目录。
    fn staging_base() -> PathBuf {
        std::env::temp_dir().join("meeting-transcriber-staging")
    }

    fn new_meeting_name(&self) -> String {
        let fmt = NSDateFormatter::new();
        fmt.setDateFormat(Some(&ns("yyyy-MM-dd HH-mm-ss")));
        let base = fmt.stringFromDate(&NSDate::date()).to_string();
        let mut name = base.clone();
        let mut n = 2;
        while Workspace::new(&Self::staging_base(), &name).root.exists() {
            name = format!("{base}-{n}");
            n += 1;
        }
        name
    }

    fn start_recording(&self) {
        let cfg = self.cfg.borrow().clone();
        let name = self.new_meeting_name();
        self.stage_hint.replace(None);
        let ws = Workspace::new(&Self::staging_base(), &name);
        if let Err(e) = ws.ensure() {
            *self.phase.borrow_mut() = Phase::Failed {
                message: format!("创建工作目录失败：{e}"),
            };
            self.apply_phase();
            return;
        }
        let terms = glossary::load(&cfg.glossary_path());
        let keyterms = glossary::keyterms(&terms);
        let archive_root = cfg.data_root_path();
        match Recorder::start(cfg, ws.clone(), keyterms) {
            Ok(rec) => {
                self.recorder.replace(Some(rec));
                self.ws.replace(Some(ws.clone()));
                self.last_seen.set(0);
                self.live_error.replace(None);
                self.recording_start.set(Some(Instant::now()));
                self.last_seconds.set(u64::MAX);
                self.last_level_draw
                    .set(Instant::now() - Duration::from_millis(200));
                if let Some(tf) = self.title_field.get() {
                    tf.setStringValue(&ns(&name));
                }
                if let Some(mf) = self.meta_field.get() {
                    mf.setStringValue(&ns(&format!(
                        "录制中（成稿后归档到 {}）· AAC-LC 16 kHz 单声道 48 kbps",
                        archive_root.display()
                    )));
                }
                if let Some(sl) = self.speaker_label.get() {
                    sl.setStringValue(&ns("识别中…"));
                }
                if let Some(l) = self.level.get() {
                    l.set_level(0.0);
                }
                self.clear_stream();
                *self.phase.borrow_mut() = Phase::Recording;
                self.apply_phase();
            }
            Err(e) => {
                *self.phase.borrow_mut() = Phase::Failed {
                    message: format!("录音启动失败：{e}"),
                };
                self.apply_phase();
            }
        }
    }

    fn on_record_clicked(&self) {
        if matches!(&*self.phase.borrow(), Phase::Recording) {
            self.stop_and_finish();
            return;
        }
        if matches!(
            &*self.phase.borrow(),
            Phase::Finishing { .. } | Phase::RequestingPermission
        ) {
            return;
        }
        if matches!(
            &*self.phase.borrow(),
            Phase::UploadFailed { .. }
                | Phase::AuthOrQuota { .. }
                | Phase::PermissionDenied { .. }
                | Phase::Failed { .. }
        ) {
            return;
        }
        match recorder::poll_permission() {
            1 => self.start_recording(),
            0 => {
                recorder::request_permission();
                *self.phase.borrow_mut() = Phase::RequestingPermission;
                self.apply_phase();
            }
            _ => {
                *self.phase.borrow_mut() = Phase::PermissionDenied {
                    message: "麦克风权限被拒绝，无法开始录音。".into(),
                };
                self.apply_phase();
            }
        }
    }

    fn stop_and_finish(&self) {
        let rec_opt = self.recorder.borrow_mut().take();
        let Some(mut rec) = rec_opt else {
            return;
        };
        let state_arc = rec.state();
        let session_opt = rec.stop();
        // 保存实时发言流（中间文件，用户手动删除）
        if let Ok(g) = state_arc.lock() {
            let mut out = String::new();
            for s in &g.segments {
                let spk = live_speaker_name(&g, &s.raw_speaker, &s.speaker);
                out.push_str(&format!(
                    "{} {}：{}{}\n",
                    segment::fmt_time(s.start),
                    spk,
                    s.text,
                    if s.pending { "（待确认）" } else { "" }
                ));
            }
            if let Some(ws) = self.ws.borrow().as_ref() {
                let _ = std::fs::write(ws.root.join("实时发言流.txt"), out);
            }
        }
        self.reset_recording_indicators();
        if let Some(recording_start) = self.recording_start.take() {
            let dur = recording_start.elapsed().as_secs_f64();
            if let Some(tf) = self.timer_field.get() {
                tf.setStringValue(&ns(&segment::fmt_time(dur)));
            }
        }
        match session_opt {
            Some(session) => self.spawn_finalize(session, false),
            None => {
                *self.phase.borrow_mut() = Phase::Failed {
                    message: "停止录音时未取到实时转写会话。".into(),
                };
                self.apply_phase();
            }
        }
    }

    fn reset_recording_indicators(&self) {
        if let Some(l) = self.level.get() {
            l.set_level(0.0);
        }
        if let Some(b) = self.record_btn.get() {
            b.set_pulse(0.0);
        }
        let app = NSApplication::sharedApplication(self.mtm);
        app.dockTile().setBadgeLabel(None);
        app.dockTile().display();
        if let Some(item) = self.status_item.get() {
            if let Some(btn) = item.button(self.mtm) {
                btn.setTitle(&ns(""));
                btn.setImage(Some(&ms_graphic()));
            }
        }
    }

    fn spawn_finalize(&self, session: RealtimeSession, is_retry: bool) {
        let ws = match self.ws.borrow().clone() {
            Some(w) => w,
            None => return,
        };
        let cfg = self.cfg.borrow().clone();
        self.retry_session.lock().unwrap().take();
        {
            let mut f = self.finish.lock().unwrap();
            *f = FinishSlot::default();
        }
        *self.phase.borrow_mut() = Phase::Finishing {
            stage: if is_retry {
                "重试上传失败的批次…".into()
            } else {
                "正在收尾：等待剩余片段上传…".into()
            },
        };
        self.live_error.replace(None);
        self.apply_phase();

        let finish = self.finish.clone();
        let hold = self.retry_session.clone();
        std::thread::spawn(move || {
            let mut session = session;
            let report = if is_retry {
                session.retry_failed()
            } else {
                session.finish()
            };
            if report.failed > 0 || report.words.is_empty() {
                let message = report
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("有 {} 批转写未成功", report.failed));
                let kind = report.error_kind.clone();
                let failed = report.failed;
                *hold.lock().unwrap() = Some(session);
                let mut f = finish.lock().unwrap();
                f.outcome = Some(FinishOutcome::NeedsRetry {
                    message,
                    kind,
                    failed,
                });
                return;
            }
            let res = pipeline::finalize_from_words(
                &cfg,
                &ws,
                &report.words,
                report.duration_secs,
                &mut |msg| {
                    if let Ok(mut f) = finish.lock() {
                        f.progress = msg.to_string();
                    }
                },
            );
            let mut f = finish.lock().unwrap();
            f.outcome = Some(match res {
                Ok(r) => FinishOutcome::Ok(r),
                Err(e) => FinishOutcome::Failed(e),
            });
        });
    }

    fn on_retry_clicked(&self) {
        let cur = std::mem::replace(&mut *self.phase.borrow_mut(), Phase::Idle);
        match cur {
            Phase::UploadFailed { .. } | Phase::AuthOrQuota { .. } => {
                *self.phase.borrow_mut() = cur;
                let session = self.retry_session.lock().unwrap().take();
                match session {
                    Some(s) => self.spawn_finalize(s, true),
                    None => {
                        *self.phase.borrow_mut() = Phase::Failed {
                            message: "没有可重试的上传会话。".into(),
                        };
                        self.apply_phase();
                    }
                }
            }
            Phase::PermissionDenied { .. } => {
                *self.phase.borrow_mut() = cur;
                recorder::open_mic_settings();
            }
            Phase::Failed { .. } => {
                self.apply_phase();
            }
            other => {
                *self.phase.borrow_mut() = other;
                if self.live_error.borrow().is_some() {
                    self.live_error.replace(None);
                    self.apply_phase();
                }
            }
        }
    }

    fn stop_recording_if_needed(&self) {
        if let Some(mut rec) = self.recorder.borrow_mut().take() {
            let _ = rec.stop();
        }
        self.reset_recording_indicators();
    }

    // ---------------- 心跳 ----------------

    fn on_tick(&self) {
        if let Some((msg, ok)) = self.test_result.lock().unwrap().take() {
            if let Some(l) = self.cfg_result.get() {
                l.setStringValue(&ns(&msg));
                let color = if ok {
                    NSColor::labelColor()
                } else {
                    NSColor::systemRedColor()
                };
                l.setTextColor(Some(&color));
            }
        }

        if matches!(&*self.phase.borrow(), Phase::RequestingPermission) {
            match recorder::poll_permission() {
                1 => self.start_recording(),
                -1 => {
                    *self.phase.borrow_mut() = Phase::PermissionDenied {
                        message: "麦克风权限被拒绝，无法开始录音。".into(),
                    };
                    self.apply_phase();
                }
                _ => {}
            }
            return;
        }

        if matches!(&*self.phase.borrow(), Phase::Recording) {
            self.tick_recording();
            return;
        }

        if matches!(&*self.phase.borrow(), Phase::Finishing { .. }) {
            self.tick_finishing();
        }
    }

    fn tick_recording(&self) {
        let mut new_lines: Vec<LiveLine> = Vec::new();
        let mut speakers: Vec<String> = Vec::new();
        let mut rec_errors: Vec<String> = Vec::new();
        let mut duration = 0.0f64;
        let mut level_val = 0.0f32;
        {
            let rec_ref = self.recorder.borrow();
            let Some(rec) = rec_ref.as_ref() else {
                return;
            };
            duration = rec.duration_secs();
            level_val = rec.level();
            rec_errors = rec.take_errors();
            let arc: Arc<Mutex<RealtimeState>> = rec.state();
            let g = arc.lock().unwrap();
            for s in &g.segments {
                let spk = live_speaker_name(&g, &s.raw_speaker, &s.speaker);
                if !spk.is_empty() && !speakers.contains(&spk) {
                    speakers.push(spk.clone());
                }
            }
            let start = self.last_seen.get();
            if start < g.segments.len() {
                for s in g.segments.iter().skip(start) {
                    let spk = live_speaker_name(&g, &s.raw_speaker, &s.speaker);
                    new_lines.push(LiveLine {
                        start: s.start,
                        speaker: spk,
                        text: s.text.clone(),
                        pending: s.pending,
                    });
                }
                self.last_seen.set(g.segments.len());
            }
        }
        if !new_lines.is_empty() {
            self.append_live_lines(&new_lines);
        }
        if !speakers.is_empty() {
            if let Some(sl) = self.speaker_label.get() {
                sl.setStringValue(&ns(&format!("{}（识别中）", speakers.join("、"))));
            }
        }
        if !rec_errors.is_empty() {
            self.live_error.replace(Some(rec_errors.join("；")));
            self.apply_phase();
        }
        let secs = duration.floor() as u64;
        if secs != self.last_seconds.get() {
            self.last_seconds.set(secs);
            let text = segment::fmt_time(secs as f64);
            if let Some(tf) = self.timer_field.get() {
                tf.setStringValue(&ns(&text));
            }
            let app = NSApplication::sharedApplication(self.mtm);
            app.dockTile().setBadgeLabel(Some(&ns(&text)));
            app.dockTile().display();
            if let Some(item) = self.status_item.get() {
                if let Some(btn) = item.button(self.mtm) {
                    btn.setTitle(&ns(&format!("● {text}")));
                }
            }
        }
        // 电平：每秒不超过 10 帧；录音按钮外环呼吸
        if self.last_level_draw.get().elapsed() >= Duration::from_millis(100) {
            self.last_level_draw.set(Instant::now());
            if let Some(l) = self.level.get() {
                l.set_level(level_val.clamp(0.0, 1.0) as f64);
            }
            let t = self
                .recording_start
                .get()
                .map(|s| s.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            let pulse = (t * std::f64::consts::PI).sin();
            if let Some(b) = self.record_btn.get() {
                b.set_pulse(pulse);
            }
        }
    }

    /// 从导入文件名提取事由：去掉开头日期/时间数字与前导分隔符。
    fn hint_from_stem(stem: &str) -> Option<String> {
        let mut s = stem.trim();
        loop {
            let trimmed = s.trim_start_matches(|c: char| {
                c.is_ascii_digit() || matches!(c, '-' | '_' | ' ' | '.')
            });
            if trimmed == s {
                break;
            }
            s = trimmed;
        }
        let cleaned: String = s
            .chars()
            .map(|c| if "/\\:*?\"<>|\n\r\t".contains(c) { '-' } else { c })
            .collect();
        let cleaned = cleaned
            .trim_matches(|c: char| c == '-' || c.is_whitespace())
            .to_string();
        if cleaned.chars().count() < 2 {
            None
        } else {
            Some(cleaned.chars().take(20).collect())
        }
    }

    /// 从成稿「## 概要」提取会议事由，用作归档文件夹名。
    fn derive_subject(md_path: &std::path::Path) -> Option<String> {
        let text = std::fs::read_to_string(md_path).ok()?;
        let mut in_summary = false;
        let mut summary = String::new();
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with("## ") {
                in_summary = t.contains("概要") || t.contains("摘要") || t.contains("总结");
                continue;
            }
            if in_summary && !t.is_empty() && !t.starts_with('-') {
                summary = t.to_string();
                break;
            }
        }
        if summary.is_empty() {
            return None;
        }
        let first = summary
            .split(|c| matches!(c, '，' | '。' | '；' | ',' | ';' | '.' | '！' | '？'))
            .next()
            .unwrap_or("")
            .trim();
        let mut s = first.to_string();
        for pre in ["本次会议", "会议", "主要", "围绕", "讨论了", "讨论", "关于", "就"] {
            if let Some(rest) = s.strip_prefix(pre) {
                if rest.trim().chars().count() >= 2 {
                    s = rest.trim().to_string();
                }
            }
        }
        let cleaned: String = s
            .chars()
            .map(|c| if "/\\:*?\"<>|\n\r\t".contains(c) { '-' } else { c })
            .collect();
        let cleaned = cleaned
            .trim_matches(|c: char| c == '-' || c.is_whitespace() || c == '.')
            .to_string();
        if cleaned.chars().count() < 2 {
            return None;
        }
        Some(cleaned.chars().take(20).collect())
    }

    fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for ent in std::fs::read_dir(src)? {
            let ent = ent?;
            let p = ent.path();
            let target = dst.join(ent.file_name());
            if p.is_dir() {
                Self::copy_dir_all(&p, &target)?;
            } else {
                std::fs::copy(&p, &target)?;
            }
        }
        Ok(())
    }

    /// 成稿后把暂存工作区归档到正式工作目录：`YYYY-MM-DD-事由`，无事由时至少 `YYYY-MM-DD`。
    fn archive_staged(&self, md_hint: &std::path::Path) -> Option<Workspace> {
        let cfg = self.cfg.borrow().clone();
        let ws = self.ws.borrow().clone()?;
        let archive_root = cfg.data_root_path();
        if std::fs::create_dir_all(&archive_root).is_err() {
            return None;
        }
        let stage_name = ws
            .root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let date_part: String = stage_name.chars().take(10).collect();
        let date = if date_part.len() == 10 && date_part.as_bytes()[4] == b'-' {
            date_part
        } else {
            let f = NSDateFormatter::new();
            f.setDateFormat(Some(&ns("yyyy-MM-dd")));
            f.stringFromDate(&NSDate::date()).to_string()
        };
        let subject = Self::derive_subject(md_hint).or_else(|| self.stage_hint.borrow().clone());
        let base = match subject {
            Some(s) => format!("{date}-{s}"),
            None => date.clone(),
        };
        let mut final_name = base.clone();
        let mut n = 2;
        while archive_root.join(&final_name).exists() {
            final_name = format!("{base}-{n}");
            n += 1;
        }
        let dest = archive_root.join(&final_name);
        if std::fs::rename(&ws.root, &dest).is_err() {
            if Self::copy_dir_all(&ws.root, &dest).is_err() {
                return None;
            }
            let _ = std::fs::remove_dir_all(&ws.root);
        }
        let new_ws = Workspace { root: dest };
        if let Ok(text) = std::fs::read_to_string(new_ws.md_path()) {
            let mut it = text.splitn(2, '\n');
            let first = it.next().unwrap_or("");
            let rest = it.next().unwrap_or("");
            if first.starts_with("# ") {
                let patched = format!("# {final_name}\n{rest}");
                let _ = std::fs::write(new_ws.md_path(), patched);
            }
        }
        self.ws.replace(Some(new_ws.clone()));
        self.stage_hint.replace(None);
        if let Some(tf) = self.title_field.get() {
            tf.setStringValue(&ns(&final_name));
        }
        Some(new_ws)
    }

    fn tick_finishing(&self) {
        let (progress, outcome) = {
            let mut f = self.finish.lock().unwrap();
            let p = f.progress.clone();
            let o = f.outcome.take();
            (p, o)
        };
        if !progress.is_empty() {
            if let Some(sf) = self.stage_field.get() {
                sf.setStringValue(&ns(&progress));
            }
        }
        let Some(outcome) = outcome else {
            return;
        };
        match outcome {
            FinishOutcome::Ok(result) => {
                let archived = self.archive_staged(&result.md_path);
                let md_path = match &archived {
                    Some(w) => w.md_path(),
                    None => result.md_path.clone(),
                };
                let md = std::fs::read_to_string(&md_path)
                    .unwrap_or_else(|e| format!("读取成稿失败：{e}"));
                self.set_stream_text(&md);
                self.scroll_stream_to_top();
                let ws_opt = self.ws.borrow().clone();
                if let Some(ws) = ws_opt.as_ref() {
                    self.refresh_meeting_meta(ws);
                    self.update_speaker_bar_from_ws(ws);
                }
                if let Some(tf) = self.timer_field.get() {
                    tf.setStringValue(&ns(&segment::fmt_time(result.duration_secs)));
                }
                *self.phase.borrow_mut() = Phase::Done(result);
                let names = self.scan_recent();
                self.populate_recent(&names);
                self.apply_phase();
            }
            FinishOutcome::NeedsRetry {
                message,
                kind,
                failed,
            } => {
                let msg = format!("{message}（失败 {failed} 批）");
                let p = match kind.as_deref() {
                    Some("auth") => Phase::AuthOrQuota {
                        kind: "鉴权失败（401）".into(),
                        message: msg,
                    },
                    Some("quota") => Phase::AuthOrQuota {
                        kind: "额度不足（402）".into(),
                        message: msg,
                    },
                    Some("rate") => Phase::AuthOrQuota {
                        kind: "请求过于频繁（429）".into(),
                        message: msg,
                    },
                    _ => Phase::UploadFailed { message: msg },
                };
                *self.phase.borrow_mut() = p;
                self.apply_phase();
            }
            FinishOutcome::Failed(e) => {
                *self.phase.borrow_mut() = Phase::Failed { message: e };
                self.apply_phase();
            }
        }
    }

    // ---------------- 打开与导出 ----------------

    fn on_open_record_clicked(&self) {
        let path = self.ws.borrow().as_ref().map(|w| w.root.clone());
        if let Some(p) = path {
            open_in_finder(&p);
        }
    }

    fn on_open_audio_clicked(&self) {
        let path = self.ws.borrow().as_ref().and_then(|w| w.any_audio_path());
        if let Some(p) = path {
            open_path(&p);
        }
    }

    /// 导入本地录音文件并直接走完整处理管线（解码 → 转写 → 声纹 → DeepSeek 复查 → 成稿）。
    fn import_audio_file(&self) {
        let panel = NSOpenPanel::openPanel(self.mtm);
        panel.setTitle(Some(&ns("选择录音文件")));
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        let types: Vec<Retained<NSString>> = [
            "m4a", "mp4", "mov", "m4v", "wav", "mp3", "aiff", "aif", "caf", "aac", "flac",
        ]
            .iter()
            .map(|e| ns(e))
            .collect();
        let arr = NSArray::from_retained_slice(&types);
        panel.setAllowedFileTypes(Some(&arr));
        if panel.runModal() != NSModalResponseOK {
            return;
        }
        let Some(url) = panel.URL() else {
            return;
        };
        let Some(path_str) = url.path() else {
            return;
        };
        let src = PathBuf::from(path_str.to_string());
        let ext = src
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "m4a".into());
        let stem = src
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "导入录音".into());
        let cfg = self.cfg.borrow().clone();
        let root = cfg.data_root_path();
        self.stage_hint.replace(Self::hint_from_stem(&stem));
        let name = self.new_meeting_name();
        let ws = Workspace::new(&Self::staging_base(), &name);
        if let Err(e) = ws.ensure() {
            *self.phase.borrow_mut() = Phase::Failed {
                message: format!("创建工作目录失败：{e}"),
            };
            self.apply_phase();
            return;
        }
        let dest = ws.root.join(format!("原始录音.{ext}"));
        if let Err(e) = std::fs::copy(&src, &dest) {
            *self.phase.borrow_mut() = Phase::Failed {
                message: format!("复制录音文件失败：{e}"),
            };
            self.apply_phase();
            return;
        }
        self.ws.replace(Some(ws.clone()));
        if let Some(tf) = self.title_field.get() {
            tf.setStringValue(&ns(&stem));
        }
        if let Some(mf) = self.meta_field.get() {
            mf.setStringValue(&ns(&format!(
                "正在导入（成稿后归档到 {}）：{}",
                root.display(),
                src.display()
            )));
        }
        if let Some(sl) = self.speaker_label.get() {
            sl.setStringValue(&ns("—"));
        }
        if let Some(tf) = self.timer_field.get() {
            tf.setStringValue(&ns("00:00:00"));
        }
        self.set_stream_text(&format!(
            "已导入 {}，正在处理…\n",
            src.display()
        ));
        {
            let mut f = self.finish.lock().unwrap();
            f.progress = "准备处理导入的录音…".into();
            f.outcome = None;
        }
        *self.phase.borrow_mut() = Phase::Finishing {
            stage: "准备处理导入的录音…".into(),
        };
        self.apply_phase();
        let finish = self.finish.clone();
        let cfg2 = cfg.clone();
        let ws2 = ws.clone();
        std::thread::spawn(move || {
            let mut progress = |msg: &str| {
                if let Ok(mut f) = finish.lock() {
                    f.progress = msg.to_string();
                }
            };
            let opts = pipeline::PipelineOptions::default();
            let outcome = match pipeline::run(&cfg2, &ws2, &opts, &mut progress) {
                Ok(r) => FinishOutcome::Ok(r),
                Err(e) => FinishOutcome::Failed(e),
            };
            if let Ok(mut f) = finish.lock() {
                f.outcome = Some(outcome);
            }
        });
    }

    fn on_export_clicked(&self) {
        let md = self
            .ws
            .borrow()
            .as_ref()
            .map(|w| w.md_path())
            .filter(|p| p.exists());
        let Some(md) = md else {
            return;
        };
        let panel = NSSavePanel::savePanel(self.mtm);
        panel.setTitle(Some(&ns("导出 Markdown")));
        let fname = md
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "会议记录.md".into());
        panel.setNameFieldStringValue(&ns(&fname));
        panel.setCanCreateDirectories(true);
        let resp = panel.runModal();
        if resp == NSModalResponseOK {
            if let Some(url) = panel.URL() {
                if let Some(p) = url.path() {
                    let dest = PathBuf::from(p.to_string());
                    if let Err(e) = std::fs::copy(&md, &dest) {
                        if let Some(l) = self.error_label.get() {
                            l.setStringValue(&ns(&format!("导出失败：{e}")));
                            l.setHidden(false);
                        }
                        if let Some(c) = self.error_card.get() {
                            c.setHidden(false);
                        }
                    }
                }
            }
        }
    }

    // ---------------- 录音中改说话人名称 ----------------

    /// 当前加载的会议是否存在可改名的说话人：
    /// 有管线终稿语音段，或展示用 Markdown 中解析到了说话人标注。
    fn current_has_editable_speakers(&self) -> bool {
        let ws_opt = self.ws.borrow();
        let Some(ws) = ws_opt.as_ref() else {
            return false;
        };
        if ws.inter_dir().join("07-终稿语音段.json").exists() {
            return true;
        }
        let md_path = if ws.md_path().exists() {
            Some(ws.md_path())
        } else {
            Self::find_display_md(&ws.root)
        };
        md_path
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| !md_speaker_counts(&t).is_empty())
            .unwrap_or(false)
    }

    fn open_speaker_dialog(&self) {
        let recording = self.recorder.borrow().is_some();
        if !recording && !self.current_has_editable_speakers() {
            if let Some(sl) = self.speaker_label.get() {
                sl.setStringValue(&ns("—（尚无会议记录，录音后或打开已有会议可修改）"));
            }
            return;
        }
        let mtm = self.mtm;
        if let Some(w) = self.spk_window.get() {
            self.fill_speaker_dialog();
            w.makeKeyAndOrderFront(None);
            unsafe {
                NSApplication::sharedApplication(mtm).activate();
            }
            return;
        }
        let w_px = 520.0;
        let h_px = 330.0;
        let (win, root) = make_frosted_window(mtm, "修改说话人", w_px, h_px, false);
        let target = self.target();

        let title = label(mtm, "修改说话人", 17.0, 0.3, &NSColor::labelColor());
        title.setFrame(frame(88.0, 15.0, 240.0, 24.0, h_px));
        root.addSubview(&title);

        let hint = NSTextField::wrappingLabelWithString(
            &ns("改名会同步到本场全部发言、成稿与说话人档案库（声纹库）；输入本场另一位说话人的名字即视为合并。"),
            mtm,
        );
        hint.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
        hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
        hint.setFrame(frame(24.0, 50.0, w_px - 48.0, 34.0, h_px));
        root.addSubview(&hint);

        let card = make_card(mtm);
        card.setFrame(frame(24.0, 96.0, w_px - 48.0, 132.0, h_px));
        root.addSubview(&card);

        let l1 = label(mtm, "说话人", 13.0, 0.0, &NSColor::labelColor());
        l1.setFrame(frame(20.0, 26.0, 80.0, 20.0, 132.0));
        card.addSubview(&l1);

        let popup = NSPopUpButton::new(mtm);
        popup.setFrame(frame(104.0, 22.0, 348.0, 28.0, 132.0));
        unsafe {
            popup.setTarget(Some(target));
            popup.setAction(Some(sel!(onSpeakerPick:)));
        }
        card.addSubview(&popup);
        self.spk_popup.set(popup).ok();

        let l2 = label(mtm, "显示名称", 13.0, 0.0, &NSColor::labelColor());
        l2.setFrame(frame(20.0, 74.0, 80.0, 20.0, 132.0));
        card.addSubview(&l2);

        let field = make_field(mtm);
        field.setFrame(frame(104.0, 70.0, 348.0, 28.0, 132.0));
        field.setPlaceholderString(Some(&ns("例如：胡老师")));
        card.addSubview(&field);
        self.spk_field.set(field).ok();

        let result = label(mtm, "", 12.0, 0.0, &NSColor::secondaryLabelColor());
        result.setFrame(frame(24.0, 238.0, w_px - 48.0, 20.0, h_px));
        root.addSubview(&result);
        self.spk_result.set(result).ok();

        let close_btn = make_button(mtm, "关闭", target, sel!(onSpeakerClose:), true);
        close_btn.setFrame(frame(w_px - 24.0 - 92.0 - 10.0 - 84.0, h_px - 20.0 - 32.0, 84.0, 32.0, h_px));
        root.addSubview(&close_btn);

        let apply_btn = make_button(mtm, "确定", target, sel!(onSpeakerApply:), true);
        apply_btn.setBezelColor(Some(&NSColor::systemIndigoColor()));
        apply_btn.setFrame(frame(w_px - 24.0 - 92.0, h_px - 20.0 - 32.0, 92.0, 32.0, h_px));
        root.addSubview(&apply_btn);

        self.spk_window.set(win.clone()).ok();
        self.fill_speaker_dialog();
        win.makeKeyAndOrderFront(None);
        unsafe {
            NSApplication::sharedApplication(mtm).activate();
        }
    }

    fn fill_speaker_dialog(&self) {
        // 收集 (key, 当前显示名, 段数)：录音中 key 为内部标号，完成后 key 为显示名
        let mut entries: Vec<(String, String, usize)> = Vec::new();
        let live = self.recorder.borrow().as_ref().map(|r| r.state());
        if let Some(arc) = live {
            let st = match arc.lock() {
                Ok(g) => g.clone(),
                Err(_) => return,
            };
            for s in &st.segments {
                if s.raw_speaker.is_empty() {
                    continue;
                }
                if let Some(e) = entries.iter_mut().find(|(k, _, _)| k == &s.raw_speaker) {
                    e.2 += 1;
                } else {
                    let cur = st
                        .speaker_names
                        .get(&s.raw_speaker)
                        .cloned()
                        .unwrap_or_else(|| segment::pretty_speaker(&s.raw_speaker));
                    entries.push((s.raw_speaker.clone(), cur, 1));
                }
            }
        } else if let Some(ws) = self.ws.borrow().as_ref() {
            let seg_path = ws.inter_dir().join("07-终稿语音段.json");
            if let Ok(text) = std::fs::read_to_string(&seg_path) {
                if let Ok(segs) = serde_json::from_str::<Vec<segment::Segment>>(&text) {
                    for s in &segs {
                        if s.speaker.is_empty() {
                            continue;
                        }
                        if let Some(e) = entries.iter_mut().find(|(k, _, _)| k == &s.speaker) {
                            e.2 += 1;
                        } else {
                            entries.push((s.speaker.clone(), s.speaker.clone(), 1));
                        }
                    }
                }
            }
            // 没有管线中间文件的历史会议（如妙记逐字稿归档目录）：从展示用 Markdown 里解析说话人
            if entries.is_empty() {
                let md_path = if ws.md_path().exists() {
                    Some(ws.md_path())
                } else {
                    Self::find_display_md(&ws.root)
                };
                if let Some(p) = md_path {
                    if let Ok(text) = std::fs::read_to_string(p) {
                        for (name, n) in md_speaker_counts(&text) {
                            entries.push((name.clone(), name, n));
                        }
                    }
                }
            }
        }
        let ids: Vec<String> = entries.iter().map(|(k, _, _)| k.clone()).collect();
        let prev_raw = self.spk_popup.get().and_then(|p| {
            let i = p.indexOfSelectedItem();
            if i >= 0 {
                self.spk_ids.borrow().get(i as usize).cloned()
            } else {
                None
            }
        });
        self.spk_ids.replace(ids.clone());
        if let Some(p) = self.spk_popup.get() {
            p.removeAllItems();
            if entries.is_empty() {
                p.addItemWithTitle(&ns("（尚未识别到说话人）"));
                p.setEnabled(false);
            } else {
                for (_, cur, n) in &entries {
                    p.addItemWithTitle(&ns(&format!("{cur}（{} 段）", n)));
                }
                let sel = prev_raw
                    .as_ref()
                    .and_then(|raw| ids.iter().position(|x| x == raw))
                    .unwrap_or(0);
                p.setEnabled(true);
                p.selectItemAtIndex(sel as isize);
            }
        }
        self.on_speaker_pick();
        if let Some(r) = self.spk_result.get() {
            r.setStringValue(&ns(""));
        }
    }

    fn on_speaker_pick(&self) {
        let idx = self
            .spk_popup
            .get()
            .map(|p| p.indexOfSelectedItem())
            .unwrap_or(-1);
        if idx < 0 {
            return;
        }
        let key = match self.spk_ids.borrow().get(idx as usize).cloned() {
            Some(x) => x,
            None => return,
        };
        let mut cur = key.clone();
        if key.starts_with("speaker_") {
            cur = segment::pretty_speaker(&key);
            let state_opt = self.recorder.borrow().as_ref().map(|r| r.state());
            if let Some(arc) = state_opt {
                if let Ok(g) = arc.lock() {
                    if let Some(n) = g.speaker_names.get(&key) {
                        cur = n.clone();
                    }
                }
            }
        }
        if let Some(f) = self.spk_field.get() {
            f.setStringValue(&ns(&cur));
        }
    }

    fn on_speaker_apply(&self) {
        let idx = self
            .spk_popup
            .get()
            .map(|p| p.indexOfSelectedItem())
            .unwrap_or(-1);
        let key = if idx >= 0 {
            self.spk_ids.borrow().get(idx as usize).cloned()
        } else {
            None
        };
        let Some(key) = key else {
            if let Some(r) = self.spk_result.get() {
                r.setStringValue(&ns("尚未识别到说话人，请等待片段上屏后再试。"));
            }
            return;
        };
        let name = self
            .spk_field
            .get()
            .map(|f| f.stringValue().to_string().trim().to_string())
            .unwrap_or_default();
        if name.is_empty() {
            if let Some(r) = self.spk_result.get() {
                r.setStringValue(&ns("请输入显示名称。"));
            }
            return;
        }
        let state_opt = self.recorder.borrow().as_ref().map(|r| r.state());
        if let Some(arc) = state_opt {
            // 录音中：改实时状态里的显示名，停止后写入词级结果
            let st_clone = match arc.lock() {
                Ok(mut g) => {
                    g.speaker_names.insert(key.clone(), name.clone());
                    g.clone()
                }
                Err(_) => return,
            };
            self.rebuild_live_stream(&st_clone);
            self.update_speaker_label_live(&st_clone);
            self.close_speaker_dialog();
            return;
        }
        // 录音完成后：同步终稿语音段、成稿与说话人档案库
        let Some(ws) = self.ws.borrow().clone() else {
            if let Some(r) = self.spk_result.get() {
                r.setStringValue(&ns("没有可修改的会议。"));
            }
            return;
        };
        let cfg = self.cfg.borrow().clone();
        let has_pipeline = ws.inter_dir().join("07-终稿语音段.json").exists() || ws.md_path().exists();
        let result: Result<usize, String> = if has_pipeline {
            pipeline::rename_speaker_in_meeting(&cfg, &ws, &key, &name)
        } else if let Some(md_path) = Self::find_display_md(&ws.root) {
            let r = Self::rename_speaker_in_markdown(&md_path, &key, &name);
            if r.is_ok() {
                let mut book = crate::embed::ProfileBook::load(&cfg.profiles_path());
                if book.rename_speaker(&key, &name) {
                    let _ = book.save(&cfg.profiles_path());
                }
            }
            r
        } else {
            Err("找不到可修改的成稿文件".into())
        };
        match result {
            Ok(_) => {
                let md_path = if ws.md_path().exists() {
                    ws.md_path()
                } else {
                    Self::find_display_md(&ws.root).unwrap_or_else(|| ws.md_path())
                };
                let md = std::fs::read_to_string(&md_path).unwrap_or_default();
                self.set_stream_text(&md);
                self.refresh_meeting_meta(&ws);
                self.update_speaker_bar_from_ws(&ws);
                self.close_speaker_dialog();
            }
            Err(e) => {
                if let Some(r) = self.spk_result.get() {
                    r.setStringValue(&ns(&format!("修改失败：{e}")));
                }
            }
        }
    }

    fn close_speaker_dialog(&self) {
        if let Some(w) = self.spk_window.get() {
            unsafe {
                w.performClose(None);
            }
        }
    }

    // ---------------- 单条发言改说话人 ----------------

    fn on_stream_double_click(&self, idx: usize) {
        let Some(md) = self.stream_md.borrow().clone() else {
            return;
        };
        let ranges = self.seg_ranges.borrow().clone();
        let Some((ord, r)) = ranges
            .iter()
            .enumerate()
            .find(|(_, r)| idx >= r.start && idx < r.end)
            .map(|(i, r)| (i, r.clone()))
        else {
            return;
        };
        let Some(line) = md.lines().nth(r.line) else {
            return;
        };
        let Some((ts, speaker, text)) = parse_md_segment_line(line) else {
            return;
        };
        self.open_seg_dialog(ord, r.line, &ts, &speaker, &text);
    }

    fn fill_seg_dialog(&self, ts: &str, speaker: &str, text: &str) {
        if let Some(p) = self.seg_preview.get() {
            p.setStringValue(&ns(&format!("{ts}  ·  当前说话人：{speaker}")));
        }
        if let Some(e) = self.seg_excerpt.get() {
            let mut excerpt: String = text.chars().take(110).collect();
            if text.chars().count() > 110 {
                excerpt.push('…');
            }
            e.setStringValue(&ns(&excerpt));
        }
        // 候选说话人取当前成稿里出现过的名字
        let mut names: Vec<String> = Vec::new();
        if let Some(ws) = self.ws.borrow().as_ref() {
            let md_path = if ws.md_path().exists() {
                Some(ws.md_path())
            } else {
                Self::find_display_md(&ws.root)
            };
            if let Some(p) = md_path {
                if let Ok(md) = std::fs::read_to_string(p) {
                    for (n, _) in md_speaker_counts(&md) {
                        names.push(n);
                    }
                }
            }
        }
        if names.is_empty() {
            names.push(speaker.to_string());
        }
        *self.seg_ids.borrow_mut() = names.clone();
        if let Some(p) = self.seg_popup.get() {
            p.removeAllItems();
            for n in &names {
                p.addItemWithTitle(&ns(n));
            }
            if let Some(i) = names.iter().position(|n| n == speaker) {
                p.selectItemAtIndex(i as isize);
            } else {
                p.selectItemAtIndex(0);
            }
        }
        if let Some(f) = self.seg_field.get() {
            f.setStringValue(&ns(speaker));
        }
        if let Some(r) = self.seg_result.get() {
            r.setStringValue(&ns(""));
        }
    }

    fn open_seg_dialog(&self, seg_idx: usize, line: usize, ts: &str, speaker: &str, text: &str) {
        *self.seg_ctx.borrow_mut() = Some(SegEditCtx { line, seg_idx });
        let mtm = self.mtm;
        if let Some(w) = self.seg_window.get() {
            self.fill_seg_dialog(ts, speaker, text);
            w.makeKeyAndOrderFront(None);
            unsafe {
                NSApplication::sharedApplication(mtm).activate();
            }
            return;
        }
        let w_px = 600.0;
        let h_px = 372.0;
        let (win, root) = make_frosted_window(mtm, "修改本段说话人", w_px, h_px, false);
        let target = self.target();

        let title = label(mtm, "修改本段说话人", 17.0, 0.3, &NSColor::labelColor());
        title.setFrame(frame(88.0, 15.0, 300.0, 24.0, h_px));
        root.addSubview(&title);

        let hint = NSTextField::wrappingLabelWithString(
            &ns("只修改这一条发言的说话人，不影响其他段落；在正文中双击其他发言可逐条修改。"),
            mtm,
        );
        hint.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
        hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
        hint.setFrame(frame(24.0, 48.0, w_px - 48.0, 34.0, h_px));
        root.addSubview(&hint);

        let card = make_card(mtm);
        card.setFrame(frame(24.0, 92.0, w_px - 48.0, 176.0, h_px));
        root.addSubview(&card);

        let preview = label(mtm, "", 13.0, 0.25, &NSColor::labelColor());
        preview.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        preview.setFrame(frame(20.0, 16.0, w_px - 48.0 - 40.0, 20.0, 176.0));
        card.addSubview(&preview);
        self.seg_preview.set(preview).ok();

        let excerpt = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        excerpt.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, 0.0)));
        excerpt.setTextColor(Some(&NSColor::secondaryLabelColor()));
        excerpt.setFrame(frame(20.0, 40.0, w_px - 48.0 - 40.0, 42.0, 176.0));
        card.addSubview(&excerpt);
        self.seg_excerpt.set(excerpt).ok();

        let l1 = label(mtm, "说话人", 13.0, 0.0, &NSColor::labelColor());
        l1.setFrame(frame(20.0, 98.0, 80.0, 20.0, 176.0));
        card.addSubview(&l1);

        let popup = NSPopUpButton::new(mtm);
        popup.setFrame(frame(104.0, 94.0, w_px - 48.0 - 124.0, 28.0, 176.0));
        unsafe {
            popup.setTarget(Some(target));
            popup.setAction(Some(sel!(onSegPick:)));
        }
        card.addSubview(&popup);
        self.seg_popup.set(popup).ok();

        let l2 = label(mtm, "显示名称", 13.0, 0.0, &NSColor::labelColor());
        l2.setFrame(frame(20.0, 136.0, 80.0, 20.0, 176.0));
        card.addSubview(&l2);

        let field = make_field(mtm);
        field.setFrame(frame(104.0, 132.0, w_px - 48.0 - 124.0, 28.0, 176.0));
        field.setPlaceholderString(Some(&ns("输入或选择说话人名称")));
        card.addSubview(&field);
        self.seg_field.set(field).ok();

        let result = label(mtm, "", 12.0, 0.0, &NSColor::systemRedColor());
        result.setFrame(frame(24.0, 278.0, w_px - 48.0, 20.0, h_px));
        root.addSubview(&result);
        self.seg_result.set(result).ok();

        let cancel_btn = make_button(mtm, "取消", target, sel!(onSegClose:), true);
        cancel_btn.setFrame(frame(
            w_px - 24.0 - 92.0 - 10.0 - 84.0,
            h_px - 20.0 - 32.0,
            84.0,
            32.0,
            h_px,
        ));
        root.addSubview(&cancel_btn);

        let apply_btn = make_button(mtm, "确定", target, sel!(onSegApply:), true);
        apply_btn.setBezelColor(Some(&NSColor::systemIndigoColor()));
        apply_btn.setFrame(frame(w_px - 24.0 - 92.0, h_px - 20.0 - 32.0, 92.0, 32.0, h_px));
        root.addSubview(&apply_btn);

        self.seg_window.set(win.clone()).ok();
        self.fill_seg_dialog(ts, speaker, text);
        win.makeKeyAndOrderFront(None);
        unsafe {
            NSApplication::sharedApplication(mtm).activate();
        }
    }

    fn on_seg_pick(&self) {
        let idx = self
            .seg_popup
            .get()
            .map(|p| p.indexOfSelectedItem())
            .unwrap_or(-1);
        if idx < 0 {
            return;
        }
        if let Some(name) = self.seg_ids.borrow().get(idx as usize).cloned() {
            if let Some(f) = self.seg_field.get() {
                f.setStringValue(&ns(&name));
            }
        }
    }

    fn on_seg_apply(&self) {
        let Some(ctx) = self.seg_ctx.borrow().clone() else {
            return;
        };
        let name = self
            .seg_field
            .get()
            .map(|f| f.stringValue().to_string().trim().to_string())
            .unwrap_or_default();
        match self.apply_segment_speaker(&ctx, &name) {
            Ok(()) => self.close_seg_dialog(),
            Err(e) => {
                if let Some(r) = self.seg_result.get() {
                    r.setStringValue(&ns(&e));
                }
            }
        }
    }

    /// 打开说话人下拉菜单（点击发言中的说话人名字触发）：列出现有说话人 + 输入新名字入口。
    fn open_seg_speaker_menu(&self, ord: usize) {
        let Some(md) = self.stream_md.borrow().clone() else {
            return;
        };
        let ranges = self.seg_ranges.borrow().clone();
        let Some(r) = ranges.get(ord).cloned() else {
            return;
        };
        let Some(line) = md.lines().nth(r.line) else {
            return;
        };
        let Some((_ts, speaker, _text)) = parse_md_segment_line(line) else {
            return;
        };
        let ctx = SegEditCtx {
            line: r.line,
            seg_idx: ord,
        };
        *self.menu_ctx.borrow_mut() = Some(ctx);
        let names: Vec<String> = md_speaker_counts(&md).into_iter().map(|(n, _)| n).collect();
        *self.seg_ids.borrow_mut() = names.clone();
        let mtm = self.mtm;
        let target = self.target();
        let menu = NSMenu::new(mtm);
        for (i, n) in names.iter().enumerate() {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &ns(n),
                    Some(sel!(onPickSpeakerMenu:)),
                    &ns(""),
                )
            };
            unsafe {
                item.setTarget(Some(target));
            }
            item.setTag(i as isize);
            if n == &speaker {
                item.setState(NSControlStateValueOn);
            }
            menu.addItem(&item);
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let custom = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns("输入新名字…"),
                Some(sel!(onPickSpeakerMenu:)),
                &ns(""),
            )
        };
        unsafe {
            custom.setTarget(Some(target));
        }
        custom.setTag(-1);
        menu.addItem(&custom);
        let Some(tv) = self.stream.get() else {
            return;
        };
        let screen_pt = NSEvent::mouseLocation();
        let win_pt = tv
            .window()
            .map(|w| w.convertPointFromScreen(screen_pt))
            .unwrap_or(screen_pt);
        let pt = tv.convertPoint_fromView(win_pt, None);
        menu.popUpMenuPositioningItem_atLocation_inView(None, pt, Some(tv));
    }

    fn on_seg_menu_pick(&self, tag: isize) {
        let Some(ctx) = self.menu_ctx.borrow().clone() else {
            return;
        };
        if tag < 0 {
            // 输入新名字：打开带输入框的对话框
            if let Some((ts, speaker, text)) = self.segment_info(&ctx) {
                self.open_seg_dialog(ctx.seg_idx, ctx.line, &ts, &speaker, &text);
            }
            return;
        }
        let Some(name) = self.seg_ids.borrow().get(tag as usize).cloned() else {
            return;
        };
        if let Err(e) = self.apply_segment_speaker(&ctx, &name) {
            if let Some((ts, speaker, text)) = self.segment_info(&ctx) {
                self.open_seg_dialog(ctx.seg_idx, ctx.line, &ts, &speaker, &text);
            }
            if let Some(r) = self.seg_result.get() {
                r.setStringValue(&ns(&format!("修改失败：{e}")));
            }
        }
    }

    fn segment_info(&self, ctx: &SegEditCtx) -> Option<(String, String, String)> {
        let md = self.stream_md.borrow().clone()?;
        let line = md.lines().nth(ctx.line)?;
        parse_md_segment_line(line)
    }

    /// 把某一条发言的说话人改为 `name`：改写成稿对应行、同步 07 终稿语音段并刷新界面。
    fn apply_segment_speaker(&self, ctx: &SegEditCtx, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("请输入说话人显示名称。".into());
        }
        let Some(ws) = self.ws.borrow().clone() else {
            return Err("没有可修改的会议。".into());
        };
        let Some(md_path) = (if ws.md_path().exists() {
            Some(ws.md_path())
        } else {
            Self::find_display_md(&ws.root)
        }) else {
            return Err("找不到可修改的成稿文件。".into());
        };
        let md = std::fs::read_to_string(&md_path).map_err(|e| format!("读取成稿失败：{e}"))?;
        let mut out = String::with_capacity(md.len() + 16);
        let mut replaced = false;
        for (i, raw) in md.split_inclusive('\n').enumerate() {
            if i != ctx.line {
                out.push_str(raw);
                continue;
            }
            let ending = if raw.ends_with("\r\n") {
                "\r\n"
            } else if raw.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let bare = raw.trim_end_matches(['\r', '\n']);
            if let Some((ts, _spk, text)) = parse_md_segment_line(bare) {
                out.push_str(&format!("- **{ts}** {name}：{text}{ending}"));
                replaced = true;
            } else {
                out.push_str(raw);
            }
        }
        if !replaced {
            return Err("这条发言已发生变化，请重新打开展示稿后再试。".into());
        }
        std::fs::write(&md_path, &out).map_err(|e| format!("写入成稿失败：{e}"))?;
        // 管线会议：同步 07 终稿语音段中对应条目的说话人，保持说话人栏与全局改名一致
        let seg_path = ws.inter_dir().join("07-终稿语音段.json");
        if seg_path.exists() {
            if let Ok(text) = std::fs::read_to_string(&seg_path) {
                if let Ok(mut segs) = serde_json::from_str::<Vec<segment::Segment>>(&text) {
                    if let Some(s) = segs.get_mut(ctx.seg_idx) {
                        s.speaker = name.to_string();
                        if let Ok(json) = serde_json::to_string_pretty(&segs) {
                            let _ = std::fs::write(&seg_path, json);
                        }
                    }
                }
            }
        }
        if !self.replace_segment_in_place(&out, ctx.seg_idx) {
            let origin = self
                .stream_scroll
                .get()
                .map(|sv| sv.contentView().bounds().origin.clone());
            match origin {
                Some(origin) => self.set_stream_text_keep_scroll(&out, origin),
                None => self.set_stream_text(&out),
            }
        }
        self.refresh_meeting_meta(&ws);
        self.update_speaker_bar_from_ws(&ws);
        Ok(())
    }

    fn close_seg_dialog(&self) {
        *self.seg_ctx.borrow_mut() = None;
        if let Some(w) = self.seg_window.get() {
            unsafe {
                w.performClose(None);
            }
        }
    }

    fn rebuild_live_stream(&self, st: &RealtimeState) {
        let lines: Vec<LiveLine> = st
            .segments
            .iter()
            .map(|s| LiveLine {
                start: s.start,
                speaker: live_speaker_name(st, &s.raw_speaker, &s.speaker),
                text: s.text.clone(),
                pending: s.pending,
            })
            .collect();
        *self.stream_md.borrow_mut() = None;
        *self.stream_live.borrow_mut() = lines.clone();
        self.show_empty_state(false);
        if let Some(tv) = self.stream.get() {
            if let Some(storage) = unsafe { tv.textStorage() } {
                let attr = render_live_lines(&lines);
                storage.setAttributedString(&attr);
            }
            self.scroll_stream_to_bottom();
        }
        self.last_seen.set(st.segments.len());
    }

    fn update_speaker_label_live(&self, st: &RealtimeState) {
        let mut names: Vec<String> = Vec::new();
        for s in &st.segments {
            let spk = live_speaker_name(st, &s.raw_speaker, &s.speaker);
            if !spk.is_empty() && !names.contains(&spk) {
                names.push(spk);
            }
        }
        if let Some(sl) = self.speaker_label.get() {
            if names.is_empty() {
                sl.setStringValue(&ns("识别中…"));
            } else {
                sl.setStringValue(&ns(&format!("{}（识别中）", names.join("、"))));
            }
        }
    }

    // ---------------- 设置 ----------------

    fn open_settings(&self) {
        let mtm = self.mtm;
        if let Some(w) = self.settings_window.get() {
            self.fill_settings_fields();
            w.makeKeyAndOrderFront(None);
            unsafe {
                NSApplication::sharedApplication(mtm).activate();
            }
            return;
        }
        let cfg = self.cfg.borrow().clone();
        let w_px = 680.0;
        let ch = 632.0;
        let (win, root) = make_frosted_window(mtm, "设置", w_px, ch, false);
        let target = self.target();

        let title = label(mtm, "设置", 18.0, 0.3, &NSColor::labelColor());
        title.setFrame(frame(88.0, 15.0, 200.0, 26.0, ch));
        root.addSubview(&title);

        let sub = label(mtm, "语音识别与文本处理服务配置", 12.0, 0.0, &NSColor::secondaryLabelColor());
        sub.setFrame(frame(24.0, 52.0, 400.0, 18.0, ch));
        root.addSubview(&sub);

        let card_w = w_px - 48.0;

        // 卡片 1：语音识别
        let card1 = make_card(mtm);
        card1.setFrame(frame(24.0, 76.0, card_w, 164.0, ch));
        root.addSubview(&card1);
        let ic1 = make_symbol_view(mtm, "waveform", 13.0, 0.3, &NSColor::systemIndigoColor());
        ic1.setFrame(frame(20.0, 20.0, 14.0, 14.0, 164.0));
        card1.addSubview(&ic1);
        let h1 = label(mtm, "语音识别", 12.0, 0.3, &NSColor::secondaryLabelColor());
        h1.setFrame(frame(40.0, 18.0, 200.0, 18.0, 164.0));
        card1.addSubview(&h1);

        // 卡片 2：文本处理
        let card2 = make_card(mtm);
        card2.setFrame(frame(24.0, 252.0, card_w, 164.0, ch));
        root.addSubview(&card2);
        let ic2 = make_symbol_view(mtm, "sparkles", 13.0, 0.3, &NSColor::systemIndigoColor());
        ic2.setFrame(frame(20.0, 20.0, 14.0, 14.0, 164.0));
        card2.addSubview(&ic2);
        let h2 = label(mtm, "文本处理", 12.0, 0.3, &NSColor::secondaryLabelColor());
        h2.setFrame(frame(40.0, 18.0, 200.0, 18.0, 164.0));
        card2.addSubview(&h2);

        // 卡片 3：网络与存储
        let card3 = make_card(mtm);
        card3.setFrame(frame(24.0, 428.0, card_w, 124.0, ch));
        root.addSubview(&card3);
        let ic3 = make_symbol_view(mtm, "network", 13.0, 0.3, &NSColor::systemIndigoColor());
        ic3.setFrame(frame(20.0, 20.0, 14.0, 14.0, 124.0));
        card3.addSubview(&ic3);
        let h3 = label(mtm, "网络与存储", 12.0, 0.3, &NSColor::secondaryLabelColor());
        h3.setFrame(frame(40.0, 18.0, 200.0, 18.0, 124.0));
        card3.addSubview(&h3);

        let proxy_chk = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &ns("启用代理"),
                Some(target),
                Some(sel!(onProxyToggle:)),
                mtm,
            )
        };
        proxy_chk.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
        proxy_chk.setToolTip(Some(&ns("勾选后网络请求经下方代理地址转发；默认不启用，直接连接")));
        proxy_chk.setFrame(frame(card_w - 20.0 - 112.0, 15.0, 112.0, 22.0, 124.0));
        proxy_chk.setState(if cfg.proxy_enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        card3.addSubview(&proxy_chk);
        self.cfg_proxy_enabled.set(proxy_chk).ok();

        let row = |card: &NSView, card_h: f64, y: f64, title: &str| -> Retained<NSTextField> {
            let l = label(mtm, title, 13.0, 0.0, &NSColor::labelColor());
            l.setFrame(frame(20.0, y + 3.0, 118.0, 20.0, card_h));
            card.addSubview(&l);
            l
        };

        row(&card1, 164.0, 46.0, "语音识别地址");
        let f_asr_base = make_field(mtm);
        f_asr_base.setFrame(frame(140.0, 46.0, card_w - 160.0, 26.0, 164.0));
        f_asr_base.setStringValue(&ns(&cfg.asr_base_url));
        card1.addSubview(&f_asr_base);
        self.cfg_asr_base.set(f_asr_base).ok();

        row(&card1, 164.0, 84.0, "语音识别密钥");
        let f_asr_key = NSSecureTextField::new(mtm);
        f_asr_key.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        f_asr_key.setFrame(frame(140.0, 84.0, card_w - 160.0, 26.0, 164.0));
        f_asr_key.setStringValue(&ns(&cfg.asr_api_key));
        card1.addSubview(&f_asr_key);
        self.cfg_asr_key.set(f_asr_key).ok();

        row(&card1, 164.0, 122.0, "语音识别模型");
        let f_asr_model = make_field(mtm);
        f_asr_model.setFrame(frame(140.0, 122.0, card_w - 160.0, 26.0, 164.0));
        f_asr_model.setStringValue(&ns(&cfg.asr_model));
        card1.addSubview(&f_asr_model);
        self.cfg_asr_model.set(f_asr_model).ok();

        row(&card2, 164.0, 46.0, "文本处理地址");
        let f_llm_base = make_field(mtm);
        f_llm_base.setFrame(frame(140.0, 46.0, card_w - 160.0, 26.0, 164.0));
        f_llm_base.setStringValue(&ns(&cfg.llm_base_url));
        card2.addSubview(&f_llm_base);
        self.cfg_llm_base.set(f_llm_base).ok();

        row(&card2, 164.0, 84.0, "文本处理密钥");
        let f_llm_key = NSSecureTextField::new(mtm);
        f_llm_key.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        f_llm_key.setFrame(frame(140.0, 84.0, card_w - 160.0, 26.0, 164.0));
        f_llm_key.setStringValue(&ns(&cfg.llm_api_key));
        card2.addSubview(&f_llm_key);
        self.cfg_llm_key.set(f_llm_key).ok();

        row(&card2, 164.0, 122.0, "文本处理模型");
        let f_llm_model = make_field(mtm);
        f_llm_model.setFrame(frame(140.0, 122.0, card_w - 160.0, 26.0, 164.0));
        f_llm_model.setStringValue(&ns(&cfg.llm_model));
        card2.addSubview(&f_llm_model);
        self.cfg_llm_model.set(f_llm_model).ok();

        row(&card3, 124.0, 44.0, "网络代理");
        let f_proxy = make_field(mtm);
        f_proxy.setFrame(frame(140.0, 44.0, card_w - 160.0, 26.0, 124.0));
        f_proxy.setStringValue(&ns(&cfg.proxy));
        f_proxy.setEnabled(cfg.proxy_enabled);
        card3.addSubview(&f_proxy);
        self.cfg_proxy.set(f_proxy).ok();

        row(&card3, 124.0, 82.0, "数据目录");
        let f_root = make_field(mtm);
        f_root.setFrame(frame(140.0, 82.0, card_w - 160.0, 26.0, 124.0));
        f_root.setStringValue(&ns(&cfg.data_root));
        card3.addSubview(&f_root);
        self.cfg_data_root.set(f_root).ok();

        let result = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        result.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
        result.setTextColor(Some(&NSColor::secondaryLabelColor()));
        result.setFrame(frame(24.0, 572.0, 400.0, 36.0, ch));
        root.addSubview(&result);
        self.cfg_result.set(result).ok();

        let test_btn = make_button(mtm, "测试连接", target, sel!(onTestConnection:), true);
        test_btn.setFrame(frame(w_px - 24.0 - 92.0 - 10.0 - 108.0, 572.0, 108.0, 32.0, ch));
        root.addSubview(&test_btn);

        let save_btn = make_button(mtm, "确定", target, sel!(onSaveSettings:), true);
        save_btn.setBezelColor(Some(&NSColor::systemIndigoColor()));
        save_btn.setFrame(frame(w_px - 24.0 - 92.0, 572.0, 92.0, 32.0, ch));
        root.addSubview(&save_btn);

        self.settings_window.set(win.clone()).ok();
        win.makeKeyAndOrderFront(None);
        unsafe {
            NSApplication::sharedApplication(mtm).activate();
        }
    }

    fn fill_settings_fields(&self) {
        let cfg = self.cfg.borrow().clone();
        if let Some(f) = self.cfg_asr_base.get() {
            f.setStringValue(&ns(&cfg.asr_base_url));
        }
        if let Some(f) = self.cfg_asr_key.get() {
            f.setStringValue(&ns(&cfg.asr_api_key));
        }
        if let Some(f) = self.cfg_asr_model.get() {
            f.setStringValue(&ns(&cfg.asr_model));
        }
        if let Some(f) = self.cfg_llm_base.get() {
            f.setStringValue(&ns(&cfg.llm_base_url));
        }
        if let Some(f) = self.cfg_llm_key.get() {
            f.setStringValue(&ns(&cfg.llm_api_key));
        }
        if let Some(f) = self.cfg_llm_model.get() {
            f.setStringValue(&ns(&cfg.llm_model));
        }
        if let Some(c) = self.cfg_proxy_enabled.get() {
            c.setState(if cfg.proxy_enabled {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
        }
        if let Some(f) = self.cfg_proxy.get() {
            f.setStringValue(&ns(&cfg.proxy));
            f.setEnabled(cfg.proxy_enabled);
        }
        if let Some(f) = self.cfg_data_root.get() {
            f.setStringValue(&ns(&cfg.data_root));
        }
    }

    fn read_field(f: Option<&Retained<NSTextField>>, fallback: &str) -> String {
        match f {
            Some(x) => x.stringValue().to_string(),
            None => fallback.to_string(),
        }
    }

    fn save_settings(&self) {
        let mut cfg = self.cfg.borrow().clone();
        cfg.asr_base_url =
            Self::read_field(self.cfg_asr_base.get(), &cfg.asr_base_url).trim().to_string();
        cfg.asr_api_key = self
            .cfg_asr_key
            .get()
            .map(|x| x.stringValue().to_string().trim().to_string())
            .unwrap_or_else(|| cfg.asr_api_key.clone());
        cfg.asr_model =
            Self::read_field(self.cfg_asr_model.get(), &cfg.asr_model).trim().to_string();
        cfg.llm_base_url =
            Self::read_field(self.cfg_llm_base.get(), &cfg.llm_base_url).trim().to_string();
        cfg.llm_api_key = self
            .cfg_llm_key
            .get()
            .map(|x| x.stringValue().to_string().trim().to_string())
            .unwrap_or_else(|| cfg.llm_api_key.clone());
        cfg.llm_model =
            Self::read_field(self.cfg_llm_model.get(), &cfg.llm_model).trim().to_string();
        cfg.proxy = Self::read_field(self.cfg_proxy.get(), &cfg.proxy).trim().to_string();
        cfg.proxy_enabled = self
            .cfg_proxy_enabled
            .get()
            .map(|c| c.state() == NSControlStateValueOn)
            .unwrap_or(false);
        cfg.data_root =
            Self::read_field(self.cfg_data_root.get(), &cfg.data_root).trim().to_string();
        match cfg.save() {
            Ok(()) => {
                self.cfg.replace(cfg);
                let names = self.scan_recent();
                self.populate_recent(&names);
                if let Some(w) = self.settings_window.get() {
                    unsafe {
                        w.performClose(None);
                    }
                }
            }
            Err(e) => {
                if let Some(l) = self.cfg_result.get() {
                    l.setStringValue(&ns(&format!("保存失败：{e}")));
                    l.setTextColor(Some(&NSColor::systemRedColor()));
                }
            }
        }
    }

    fn on_proxy_toggled(&self) {
        let on = self
            .cfg_proxy_enabled
            .get()
            .map(|c| c.state() == NSControlStateValueOn)
            .unwrap_or(false);
        if let Some(f) = self.cfg_proxy.get() {
            f.setEnabled(on);
        }
    }

    fn test_connection(&self) {
        if let Some(l) = self.cfg_result.get() {
            l.setStringValue(&ns("正在测试连接…"));
            l.setTextColor(Some(&NSColor::secondaryLabelColor()));
        }
        let cfg = self.cfg.borrow().clone();
        let slot = self.test_result.clone();
        std::thread::spawn(move || {
            let a = asr::check_auth(&cfg);
            let b = revise::check_llm(&cfg);
            let (msg, ok) = match (a, b) {
                (Ok(x), Ok(y)) => (format!("连接正常：语音识别 {x}；文本处理 {y}"), true),
                (Err(x), Ok(y)) => (
                    format!("语音识别失败：{}\n文本处理正常：{y}", pipeline::describe_error(&x)),
                    false,
                ),
                (Ok(x), Err(y)) => (
                    format!("语音识别正常：{x}\n文本处理失败：{}", pipeline::describe_error(&y)),
                    false,
                ),
                (Err(x), Err(y)) => (
                    format!(
                        "语音识别失败：{}\n文本处理失败：{}",
                        pipeline::describe_error(&x),
                        pipeline::describe_error(&y)
                    ),
                    false,
                ),
            };
            if let Ok(mut g) = slot.lock() {
                *g = Some((msg, ok));
            }
        });
    }
}

fn open_path(p: &std::path::Path) {
    let s = p.to_string_lossy().to_string();
    let url = NSURL::fileURLWithPath(&ns(&s));
    unsafe {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

fn open_in_finder(p: &std::path::Path) {
    open_path(p);
}

// ---------------- 菜单 ----------------

fn build_menu(delegate: &Delegate, mtm: MainThreadMarker) {
    let main = NSMenu::new(mtm);
    let app_item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns("Meeting Transcriber"),
            None,
            &ns(""),
        )
    };
    let app_menu = NSMenu::new(mtm);
    let about = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns("关于 Meeting Transcriber"),
            Some(sel!(orderFrontStandardAboutPanel:)),
            &ns(""),
        )
    };
    let settings = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns("设置…"),
            Some(sel!(onSettings:)),
            &ns(","),
        )
    };
    let quit = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns("退出 Meeting Transcriber"),
            Some(sel!(quitApp:)),
            &ns("q"),
        )
    };
    let po: &ProtocolObject<dyn NSApplicationDelegate> = ProtocolObject::from_ref(delegate);
    let target: &AnyObject = po.as_ref();
    unsafe {
        about.setTarget(Some(target));
        settings.setTarget(Some(target));
        quit.setTarget(Some(target));
    }
    app_menu.addItem(&about);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&settings);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&quit);
    app_item.setSubmenu(Some(&app_menu));
    main.addItem(&app_item);

    let edit_item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns("编辑"),
            None,
            &ns(""),
        )
    };
    let edit_menu = NSMenu::new(mtm);
    for (title, action, key) in [
        ("撤销", sel!(undo:), "z"),
        ("拷贝", sel!(copy:), "c"),
        ("粘贴", sel!(paste:), "v"),
        ("全选", sel!(selectAll:), "a"),
    ] {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns(title),
                Some(action),
                &ns(key),
            )
        };
        edit_menu.addItem(&item);
    }
    edit_item.setSubmenu(Some(&edit_menu));
    main.addItem(&edit_item);
    unsafe {
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&main));
    }
}

/// 启动图形界面（必须在主线程调用）。
pub fn run() -> i32 {
    let mtm = MainThreadMarker::new().expect("图形界面必须在主线程启动");
    let app = NSApplication::sharedApplication(mtm);
    apply_system_appearance(mtm);
    let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let delegate = Delegate::new(mtm);
    unsafe {
        app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    }
    build_menu(&delegate, mtm);
    #[allow(deprecated)]
    unsafe {
        app.activateIgnoringOtherApps(true);
    }
    app.run();
    drop(delegate);
    0
}
