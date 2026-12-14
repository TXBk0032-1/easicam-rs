//! 展台主窗口拥有的非模态设置窗口。

use crate::device_control::{FocusCommand, FocusMode, FocusState};
use crate::enhance::Feature;
use crate::ink_predict::{PredictionMode, PredictionSettings};
use crate::storage::FocusChange;
use crate::theme::Appearance;
use crate::ui::{ComboId, Command, Model};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetCapture, GetFocus, ReleaseCapture, SetCapture, VK_ESCAPE, VK_NEXT, VK_PRIOR,
    VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

#[path = "settings_style.rs"]
mod style;
use style::{HEADER, RAIL, Scroll, client_rect, repaint};

pub(super) const MESSAGE: u32 = WM_APP + 12;
const CLASS: PCWSTR = w!("EasiCamSettings");
const CONTENT: i32 = RAIL + 28;
const TBM_GETPOS: u32 = WM_USER;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Camera,
    Capture,
    Display,
    Prediction,
    Files,
}

impl Page {
    const ALL: [(Self, &'static str); 5] = [
        (Self::Camera, "摄像头"),
        (Self::Capture, "拍摄选项"),
        (Self::Display, "显示与笔迹"),
        (Self::Prediction, "笔尖预测"),
        (Self::Files, "文件管理"),
    ];

    fn height(self) -> i32 {
        match self {
            Self::Camera => 1114,
            Self::Capture => 390,
            Self::Display => 355,
            Self::Prediction => 470,
            Self::Files => 438,
        }
    }
}

pub(super) enum Action {
    Command(Command),
    Focus(FocusCommand),
    FocusSetting(FocusChange),
    Calibration(CalibrationAction),
    InkPressure(u8),
    SteadyInk(bool),
    Enhance(Feature, bool),
    Prediction(PredictionSettings),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CalibrationAction {
    Distance(Option<u16>),
    Recall(u16),
    SaveCalibration,
    Desk(bool),
    CompareDesk,
    ClearLearned,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FocusDisplay {
    pub progress: Option<(usize, usize)>,
    pub state: Option<FocusState>,
    pub pending: bool,
    pub failed: bool,
    pub experimental: bool,
    pub calibration_available: bool,
    pub saved_position: Option<i32>,
    pub desk_status: &'static str,
    pub desk_enabled: bool,
    pub desk_saved: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
enum Id {
    Heading = 100,
    Camera,
    Resolution,
    Rate,
    Auto,
    Lock,
    Refresh,
    Slider,
    Value,
    Apply,
    Status,
    SoftwareFocus,
    SaveCalibration,
    PredictFocus,
    LearnFocus,
    LearnStatus,
    ClearLearned,
    Distance,
    Fit,
    ResetFit,
    Recall,
    Points,
    CalibrationStatus,
    Desk,
    DeskReset,
    CompareDesk,
    DeskStatus,
    Theme,
    Pressure,
    PressureValue,
    ApplyPressure,
    SteadyInk,
    Photos,
    Data,
    OpenPhotos,
    ChangePhotos,
    OpenData,
    Retention,
    LogLevel,
    Quality,
    Denoise,
    Enhance,
    Balance,
    Paper,
    Contrast,
    Sharpen,
    Flicker,
    Shadow,
    Protect,
    Adaptive,
    Fixed,
    Off,
    Speed,
    SpeedValue,
    Acceleration,
    AccelerationValue,
    TurnRate,
    TurnRateValue,
    TurnAcceleration,
    TurnAccelerationValue,
    ResetPrediction,
    ApplyPrediction,
    Close,
    CameraTab = 200,
    CaptureTab,
    DisplayTab,
    PredictionTab,
    FilesTab,
}

const FEATURES: [(Id, Feature, &str); 8] = [
    (Id::Enhance, Feature::Master, "图像增强（实验性）"),
    (Id::Balance, Feature::Balance, "自动白平衡"),
    (Id::Paper, Feature::Paper, "纸面亮度均衡"),
    (Id::Contrast, Feature::Contrast, "增强文字对比度"),
    (Id::Sharpen, Feature::Sharpen, "轻度锐化"),
    (Id::Flicker, Feature::Flicker, "减轻亮度闪烁（直播）"),
    (Id::Shadow, Feature::Shadow, "提亮阴影"),
    (Id::Protect, Feature::Protect, "保护彩色笔迹"),
];
const TABS: [Id; Page::ALL.len()] = [
    Id::CameraTab,
    Id::CaptureTab,
    Id::DisplayTab,
    Id::PredictionTab,
    Id::FilesTab,
];
const MODES: [(Id, PredictionMode, &str); 3] = [
    (Id::Adaptive, PredictionMode::Adaptive, "自适应"),
    (Id::Fixed, PredictionMode::Fixed, "固定"),
    (Id::Off, PredictionMode::Off, "关闭"),
];
const WEIGHTS: [(Id, Id, &str, &str); 4] = [
    (
        Id::Speed,
        Id::SpeedValue,
        "速度",
        "快写时多向前预测，慢写时少预测。",
    ),
    (
        Id::Acceleration,
        Id::AccelerationValue,
        "加速度",
        "速度突变时缩短预测，减速时更明显。",
    ),
    (
        Id::TurnRate,
        Id::TurnRateValue,
        "转弯速度",
        "转弯越急，预测越短。",
    ),
    (
        Id::TurnAcceleration,
        Id::TurnAccelerationValue,
        "转弯加速度",
        "转向突然变化时减少笔尖过冲。",
    ),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Label,
    Button,
    Navigation,
    Combo,
    Radio,
    CheckBox,
    Slider,
    Edit,
    Path,
}

impl Kind {
    fn native(self) -> (PCWSTR, u32) {
        let tab = WS_TABSTOP.0;
        match self {
            Self::Label => (w!("STATIC"), 0),
            Self::Button => (w!("BUTTON"), tab),
            Self::Navigation => (w!("BUTTON"), tab | BS_OWNERDRAW as u32),
            Self::Combo => (
                w!("COMBOBOX"),
                (CBS_DROPDOWNLIST as u32) | WS_VSCROLL.0 | tab,
            ),
            Self::Radio => (w!("BUTTON"), (BS_RADIOBUTTON as u32) | tab),
            Self::CheckBox => (w!("BUTTON"), (BS_AUTOCHECKBOX as u32) | tab),
            Self::Slider => (TRACKBAR_CLASSW, TBS_NOTICKS | tab),
            Self::Edit => (w!("EDIT"), ES_AUTOHSCROLL as u32 | tab),
            Self::Path => (w!("EDIT"), (ES_READONLY | ES_AUTOHSCROLL) as u32 | tab),
        }
    }
}

struct Control {
    hwnd: HWND,
    kind: Kind,
    id: Option<Id>,
    page: Option<Page>,
    pos: [i32; 4],
}

#[derive(Default)]
struct Choices {
    items: Vec<(Command, String, bool)>,
    unavailable: bool,
}

struct Window {
    hwnd: HWND,
    body: HWND,
    thumb_drag: Option<i32>,
    owner: HWND,
    page: Page,
    controls: Vec<Control>,
    dpi: u32,
    font: HFONT,
    heading_font: HFONT,
    scroll: i32,
    choices: [(Id, Choices); 7],
    focus: Option<FocusDisplay>,
    ink_pressure: Option<u8>,
    prediction: Option<PredictionSettings>,
    enhancement_open: bool,
    camera_open: bool,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
    static ACTIONS: RefCell<VecDeque<Action>> = const { RefCell::new(VecDeque::new()) };
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub(super) fn is_open() -> bool {
    WINDOW.with(|window| window.borrow().is_some())
}

pub(super) fn close() {
    let hwnd = WINDOW.with(|window| window.borrow().as_ref().map(|window| window.hwnd));
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

pub(super) fn handle() -> Option<HWND> {
    WINDOW.with(|window| window.borrow().as_ref().map(|window| window.hwnd))
}

pub(super) fn take_actions() -> VecDeque<Action> {
    ACTIONS.with(|queue| std::mem::take(&mut *queue.borrow_mut()))
}

pub(super) fn translate(msg: &MSG) -> bool {
    handle().is_some_and(|hwnd| unsafe {
        if msg.hwnd != hwnd && !IsChild(hwnd, msg.hwnd).as_bool() {
            return false;
        }
        if msg.message == WM_KEYDOWN && msg.wParam.0 == usize::from(VK_ESCAPE.0) {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            return true;
        }
        if msg.message == WM_KEYDOWN
            && (msg.wParam.0 == VK_PRIOR.0 as usize || msg.wParam.0 == VK_NEXT.0 as usize)
        {
            let mut handled = false;
            with_window(|w| {
                if !w
                    .controls
                    .iter()
                    .any(|c| c.hwnd == msg.hwnd && matches!(c.kind, Kind::Combo | Kind::Slider))
                {
                    let step = w.scroll_area().view;
                    w.scroll_to(
                        w.scroll
                            + if msg.wParam.0 == VK_PRIOR.0 as usize {
                                -step
                            } else {
                                step
                            },
                    );
                    handled = true;
                }
            });
            if handled {
                return true;
            }
        }
        let handled = IsDialogMessageW(hwnd, msg).as_bool();
        if handled && msg.message == WM_KEYDOWN && msg.wParam.0 == VK_TAB.0 as usize {
            with_window(|w| {
                let focus = GetFocus();
                if IsChild(w.body, focus).as_bool() {
                    let mut rect = RECT::default();
                    let mut viewport = RECT::default();
                    if GetWindowRect(focus, &mut rect).is_ok()
                        && GetWindowRect(w.body, &mut viewport).is_ok()
                    {
                        let pad = w.px(8);
                        w.scroll_to(
                            w.scroll
                                + (rect.top - viewport.top - pad).min(0)
                                + (rect.bottom - viewport.bottom + pad).max(0),
                        );
                    }
                }
            });
        }
        handled
    })
}

pub(super) fn show(owner: HWND, page: Page) -> Result<()> {
    if let Some(hwnd) = handle() {
        select_page(hwnd, page);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
        return Ok(());
    }
    let hwnd = create(owner, page)?;
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

fn create(owner: HWND, page: Page) -> Result<HWND> {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
    let scale = |n| n * crate::win_compat::window_dpi(owner) as i32 / 96;
    let mut owner_rect = RECT::default();
    unsafe {
        GetWindowRect(owner, &mut owner_rect)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: super::app_icon(instance, SM_CXICON),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // 重开窗口时复用本进程已注册的窗口类。
        RegisterClassW(&class);
        let (width, height) = (scale(736), scale(520));
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            CLASS,
            w!("EasiCam 设置"),
            WS_POPUP | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN,
            owner_rect.left + ((owner_rect.right - owner_rect.left - width) / 2).max(0),
            owner_rect.top + ((owner_rect.bottom - owner_rect.top - height) / 2).max(0),
            width.min(owner_rect.right - owner_rect.left),
            height.min(owner_rect.bottom - owner_rect.top),
            Some(owner),
            None,
            Some(instance),
            None,
        )?;
        // 支持圆角的系统使用 DWM 裁剪，旧版 Windows 保留直角。
        use windows::Win32::Graphics::Dwm::*;
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let window = Window::new(hwnd, owner, page, instance);
        match window {
            Ok(window) => WINDOW.with(|slot| *slot.borrow_mut() = Some(window)),
            Err(error) => {
                let _ = DestroyWindow(hwnd);
                return Err(error);
            }
        }
        select_page(hwnd, page);
        Ok(hwnd)
    }
}

fn with_window(f: impl FnOnce(&mut Window)) {
    WINDOW.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut()
            && let Some(window) = slot.as_mut()
        {
            f(window);
        }
    });
}

fn select_page(hwnd: HWND, page: Page) {
    with_window(|window| {
        window.page = page;
        window.scroll = 0;
        window.layout();
        window.text(
            Id::Heading,
            match page {
                Page::Camera => "摄像头设置",
                Page::Capture => "拍摄选项",
                Page::Display => "显示与笔迹设置",
                Page::Prediction => "笔尖预测",
                Page::Files => "文件管理",
            },
        );
        for id in TABS {
            unsafe {
                let _ = InvalidateRect(Some(window.child(id)), None, false);
            }
        }
    });
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

pub(super) fn sync(
    model: &Model,
    data_path: &str,
    focus: FocusDisplay,
    settings: &crate::storage::Settings,
    distances: &str,
) {
    with_window(|window| {
        window.camera_open = model.current_camera.is_some() && model.is_live;
        window.combo(
            Id::Camera,
            model.combo_entries(ComboId::Camera),
            !model.cameras.is_empty(),
            "未检测到设备",
        );
        window.combo(
            Id::Resolution,
            model.combo_entries(ComboId::Resolution),
            window.camera_open,
            "未检测到设备",
        );
        window.combo(
            Id::Rate,
            vec![
                (
                    Command::SetHighFrameRate(false),
                    "低".into(),
                    !model.prefer_high_frame_rate,
                ),
                (
                    Command::SetHighFrameRate(true),
                    "高".into(),
                    model.prefer_high_frame_rate,
                ),
            ],
            window.camera_open && model.presenter.is_some_and(|p| p.rate_setting),
            "未检测到设备",
        );
        window.combo(
            Id::Theme,
            vec![
                (
                    Command::SetAppearance(Appearance::Light),
                    "浅色".into(),
                    model.appearance == Appearance::Light,
                ),
                (
                    Command::SetAppearance(Appearance::Dark),
                    "深色".into(),
                    model.appearance == Appearance::Dark,
                ),
            ],
            true,
            "",
        );
        let mut retention = model.combo_entries(ComboId::Retention);
        if model.retention_enabled && !retention.iter().any(|entry| entry.2) {
            retention.push((
                Command::SetRetention(model.retention_days),
                format!("保留 {} 天", model.retention_days),
                true,
            ));
        }
        window.combo(Id::Retention, retention, true, "");
        window.combo(
            Id::Quality,
            [
                (75, "节省空间"),
                (90, "标准"),
                (95, "高清（推荐）"),
                (100, "最高"),
            ]
            .into_iter()
            .map(|(q, label)| {
                (
                    Command::SetJpegQuality(q),
                    format!("{label}   {q}"),
                    q == settings.photo_quality(),
                )
            })
            .collect(),
            true,
            "",
        );
        window.send(
            Id::Denoise,
            BM_SETCHECK,
            usize::from(settings.auto_denoise),
            0,
        );
        window.send(
            Id::SteadyInk,
            BM_SETCHECK,
            usize::from(settings.steady_ink),
            0,
        );
        let detailed = settings.detailed_logging;
        window.combo(
            Id::LogLevel,
            vec![
                (Command::SetDetailedLogging(false), "普通".into(), !detailed),
                (Command::SetDetailedLogging(true), "详细".into(), detailed),
            ],
            true,
            "",
        );
        window.text_if_changed(Id::Photos, &model.storage_path);
        window.text_if_changed(Id::Data, data_path);
        window.update_learning(&settings.software_focus, focus);
        window.text_if_changed(
            Id::Points,
            if distances.is_empty() {
                "当前设备及分辨率还没有距离标定。"
            } else {
                distances
            },
        );
        window.enable(
            Id::ResetFit,
            focus.calibration_available && !distances.is_empty(),
        );
        window.update_enhancement(settings.enhancement);
        window.update_focus(focus);
        window.update_pressure(model.ink_pressure);
        window.update_prediction(model.prediction);
    });
}

impl Window {
    fn new(hwnd: HWND, owner: HWND, page: Page, instance: HINSTANCE) -> Result<Self> {
        let dpi = crate::win_compat::window_dpi(hwnd);
        let body = style::viewport(hwnd, instance)?;
        let mut window = Self {
            hwnd,
            body,
            thumb_drag: None,
            owner,
            page,
            dpi,
            controls: Vec::new(),
            scroll: 0,
            font: HFONT::default(),
            heading_font: HFONT::default(),
            choices: [
                Id::Camera,
                Id::Resolution,
                Id::Rate,
                Id::Theme,
                Id::Retention,
                Id::LogLevel,
                Id::Quality,
            ]
            .map(|id| (id, Choices::default())),
            focus: None,
            ink_pressure: None,
            prediction: None,
            enhancement_open: false,
            camera_open: false,
        };

        let widgets = unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_BAR_CLASSES,
            })
        };
        if !widgets.as_bool() {
            return Err(windows::core::Error::from_thread());
        }

        use Kind::*;
        let (camera, display, files) = (Some(Page::Camera), Some(Page::Display), Some(Page::Files));
        let capture = Some(Page::Capture);
        let x = CONTENT;
        for (i, ((_, text), id)) in Page::ALL.into_iter().zip(TABS).enumerate() {
            window.add(
                instance,
                None,
                (
                    Navigation,
                    Some(id),
                    text,
                    [12, 78 + i as i32 * 50, RAIL - 24, 42],
                ),
            )?;
        }

        window.add(
            instance,
            None,
            (Label, Some(Id::Heading), "", [x, 16, -48, 34]),
        )?;
        window.add(
            instance,
            None,
            (Button, Some(Id::Close), "关闭设置", [-54, 13, 38, 38]),
        )?;
        for (page, kind, id, text, pos) in [
            (capture, Label, None, "照片画质（JPEG）", [x, 79, 0, 24]),
            (capture, Combo, Some(Id::Quality), "", [x, 105, 230, 160]),
            (
                capture,
                Label,
                None,
                "数值越高，字迹细节保留越多，照片文件也越大。",
                [x, 146, 0, 44],
            ),
            (
                capture,
                CheckBox,
                Some(Id::Denoise),
                "自动降噪",
                [x, 200, 185, 28],
            ),
            (
                capture,
                Label,
                None,
                "根据画面噪声自动调节强度，保护文字和彩色笔迹边缘。",
                [x, 235, 0, 50],
            ),
            (
                capture,
                Label,
                None,
                "拍照时会等待对焦稳定。冻结画面按当前帧保存。",
                [x, 295, 0, 48],
            ),
            (camera, Label, None, "信号源", [x, 79, 0, 24]),
            (camera, Combo, Some(Id::Camera), "", [x, 104, 0, 230]),
            (camera, Label, None, "分辨率", [x, 162, -134, 24]),
            (camera, Combo, Some(Id::Resolution), "", [x, 188, -134, 230]),
            (camera, Label, None, "帧率偏好", [-140, 162, 116, 24]),
            (camera, Combo, Some(Id::Rate), "", [-140, 188, 116, 130]),
            (camera, Label, None, "对焦", [x, 250, 0, 24]),
            (camera, Radio, Some(Id::Auto), "自动", [x, 278, 75, 28]),
            (camera, Radio, Some(Id::Lock), "手动", [x + 82, 278, 75, 28]),
            (
                camera,
                Button,
                Some(Id::Refresh),
                "读取状态",
                [-120, 276, 96, 32],
            ),
            (camera, Slider, Some(Id::Slider), "", [x, 321, -180, 36]),
            (camera, Edit, Some(Id::Value), "", [-192, 325, 82, 28]),
            (camera, Button, Some(Id::Apply), "应用", [-98, 325, 74, 28]),
            (camera, Label, Some(Id::Status), "", [x, 367, 0, 43]),
            (
                camera,
                CheckBox,
                Some(Id::SoftwareFocus),
                "软件对焦（实验性）",
                [x, 414, 218, 28],
            ),
            (
                camera,
                Button,
                Some(Id::SaveCalibration),
                "保存桌面焦点",
                [-150, 412, 126, 32],
            ),
            (
                camera,
                Label,
                Some(Id::CalibrationStatus),
                "",
                [x, 458, 0, 46],
            ),
            (
                camera,
                Label,
                None,
                "展台梯形校正（实验性）",
                [x, 534, 0, 24],
            ),
            (
                camera,
                Button,
                Some(Id::Desk),
                "用 A4 纸校正",
                [x, 563, 125, 31],
            ),
            (
                camera,
                Button,
                Some(Id::DeskReset),
                "恢复原画",
                [x + 137, 563, 96, 31],
            ),
            (
                camera,
                Button,
                Some(Id::CompareDesk),
                "对比 3 秒",
                [x + 241, 563, 86, 31],
            ),
            (camera, Label, Some(Id::DeskStatus), "", [x, 604, 0, 52]),
            (
                camera,
                CheckBox,
                Some(Id::PredictFocus),
                "两帧估焦（实验性）",
                [x, 666, 240, 28],
            ),
            (
                camera,
                CheckBox,
                Some(Id::LearnFocus),
                "自动学习焦点（实验性）",
                [x, 702, 228, 30],
            ),
            (
                camera,
                Button,
                Some(Id::ClearLearned),
                "清除学习记录",
                [-138, 701, 114, 31],
            ),
            (camera, Label, Some(Id::LearnStatus), "", [x, 742, 0, 74]),
            (
                camera,
                Label,
                None,
                "手动距离标定（可选）　手动调清细字，输入镜头到纸面的厘米数。标定会向两侧各试一步再回位。",
                [x, 824, 0, 78],
            ),
            (camera, Edit, Some(Id::Distance), "", [x, 906, 60, 28]),
            (camera, Label, None, "厘米", [x + 68, 909, 45, 25]),
            (
                camera,
                Button,
                Some(Id::Fit),
                "标定此距离",
                [x + 115, 904, 102, 32],
            ),
            (
                camera,
                Button,
                Some(Id::ResetFit),
                "清除记录",
                [x + 225, 904, 92, 32],
            ),
            (
                camera,
                Button,
                Some(Id::Recall),
                "按距离调焦（标定范围内）",
                [x, 946, 240, 32],
            ),
            (camera, Label, Some(Id::Points), "", [x, 988, 0, 116]),
            (display, Label, None, "主题", [x, 79, 0, 24]),
            (display, Combo, Some(Id::Theme), "", [x, 104, 168, 120]),
            (display, Label, None, "笔压强度", [x, 155, 0, 24]),
            (display, Slider, Some(Id::Pressure), "", [x, 182, -154, 36]),
            (
                display,
                Label,
                Some(Id::PressureValue),
                "",
                [-149, 190, 55, 24],
            ),
            (
                display,
                Button,
                Some(Id::ApplyPressure),
                "应用",
                [-98, 183, 74, 29],
            ),
            (
                display,
                Label,
                None,
                "0% 等宽，100% 完整压感。应用到新笔画。",
                [x, 227, 0, 42],
            ),
            (
                display,
                CheckBox,
                Some(Id::SteadyInk),
                "慢速书写防抖",
                [x, 270, 240, 28],
            ),
            (
                display,
                Label,
                None,
                "轻微平滑慢写时的抖动，保留起笔和收笔位置。",
                [x, 306, 0, 46],
            ),
            (files, Label, None, "照片位置", [x, 79, 0, 24]),
            (files, Path, Some(Id::Photos), "", [x, 104, 0, 27]),
            (
                files,
                Button,
                Some(Id::OpenPhotos),
                "打开",
                [x, 140, 75, 29],
            ),
            (
                files,
                Button,
                Some(Id::ChangePhotos),
                "更改…",
                [x + 87, 140, 82, 29],
            ),
            (files, Label, None, "数据目录", [x, 190, 0, 24]),
            (files, Path, Some(Id::Data), "", [x, 215, -100, 27]),
            (
                files,
                Button,
                Some(Id::OpenData),
                "打开",
                [-99, 215, 75, 29],
            ),
            (files, Label, None, "自动清理", [x, 259, 0, 24]),
            (files, Combo, Some(Id::Retention), "", [x, 283, 168, 175]),
            (files, Label, None, "日志级别", [x, 328, 0, 24]),
            (files, Combo, Some(Id::LogLevel), "", [x, 353, 168, 120]),
            (
                files,
                Label,
                None,
                "详细日志记录采集、渲染、重连和对焦情况。",
                [x, 392, 0, 46],
            ),
        ] {
            window.add(instance, page, (kind, id, text, pos))?;
        }
        for (i, (id, _, label)) in FEATURES.into_iter().enumerate() {
            let indent = if i == 0 { 0 } else { 24 };
            window.add(
                instance,
                capture,
                (
                    CheckBox,
                    Some(id),
                    label,
                    [x + indent, 350 + i as i32 * 36, 0, 30],
                ),
            )?;
        }
        window.add_prediction_controls(instance)?;
        window.fonts();
        window.send(Id::Pressure, TBM_SETRANGEMAX, 1, 100);
        window.send(Id::Pressure, TBM_SETLINESIZE, 0, 1);
        Ok(window)
    }

    fn add_prediction_controls(&mut self, instance: HINSTANCE) -> Result<()> {
        use Kind::*;
        let page = Some(Page::Prediction);
        let x = CONTENT;
        for (i, (id, _, text)) in MODES.into_iter().enumerate() {
            self.add(
                instance,
                page,
                (Radio, Some(id), text, [x + 96 * i as i32, 70, 90, 30]),
            )?;
        }
        self.add(
            instance,
            page,
            (
                Label,
                None,
                "自适应权重可调至 0%–200%。100% 为默认值，0% 忽略该项。",
                [x, 110, 0, 46],
            ),
        )?;
        for (i, (slider, value, label, hint)) in WEIGHTS.into_iter().enumerate() {
            let y = 158 + 65 * i as i32;
            self.add(instance, page, (Label, None, label, [x, y + 4, 90, 24]))?;
            self.add(
                instance,
                page,
                (Slider, Some(slider), "", [x + 90, y, -60, 30]),
            )?;
            self.add(
                instance,
                page,
                (Label, Some(value), "", [-78, y + 4, 54, 24]),
            )?;
            self.add(instance, page, (Label, None, hint, [x, y + 33, 0, 24]))?;
            self.send(slider, TBM_SETRANGEMAX, 1, 200);
        }
        self.add(
            instance,
            page,
            (
                Button,
                Some(Id::ResetPrediction),
                "恢复默认",
                [x, 428, 106, 34],
            ),
        )?;
        self.add(
            instance,
            page,
            (
                Button,
                Some(Id::ApplyPrediction),
                "应用",
                [-118, 428, 94, 34],
            ),
        )
    }

    fn add(
        &mut self,
        instance: HINSTANCE,
        page: Option<Page>,
        (kind, id, text, pos): (Kind, Option<Id>, &str, [i32; 4]),
    ) -> Result<()> {
        let (class, style) = kind.native();
        let text = utf16(text);
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(text.as_ptr()),
                WS_CHILD | WINDOW_STYLE(style),
                0,
                0,
                0,
                0,
                Some(if page.is_some() { self.body } else { self.hwnd }),
                id.map(|id| HMENU(id as usize as *mut _)),
                Some(instance),
                None,
            )?
        };
        style::skin(hwnd, kind)?;
        self.controls.push(Control {
            hwnd,
            kind,
            id,
            page,
            pos,
        });
        Ok(())
    }

    fn px(&self, value: i32) -> i32 {
        value * self.dpi as i32 / 96
    }

    fn fonts(&mut self) {
        unsafe {
            let create = |size, weight| {
                CreateFontW(
                    -self.px(size),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Microsoft YaHei UI"),
                )
            };
            let (normal, heading) = (create(14, 400), create(20, 600));
            for widget in &self.controls {
                let font = if widget.id == Some(Id::Heading) {
                    heading
                } else {
                    normal
                };
                let font = if font.is_invalid() {
                    GetStockObject(DEFAULT_GUI_FONT).0
                } else {
                    font.0
                };
                SendMessageW(
                    widget.hwnd,
                    WM_SETFONT,
                    Some(WPARAM(font as usize)),
                    Some(LPARAM(1)),
                );
                if widget.kind == Kind::Combo {
                    SendMessageW(
                        widget.hwnd,
                        CB_SETITEMHEIGHT,
                        Some(WPARAM(usize::MAX)),
                        Some(LPARAM(self.px(32) as isize)),
                    );
                }
            }
            delete_font(self.font);
            delete_font(self.heading_font);
            self.font = normal;
            self.heading_font = heading;
        }
    }

    fn scroll_area(&self) -> Scroll {
        let extra = if self.page == Page::Capture && self.enhancement_open {
            7 * 36
        } else {
            0
        };
        Scroll::new(
            client_rect(self.hwnd).bottom - self.px(HEADER + 6),
            self.px(self.page.height() + extra + 20 - HEADER),
            self.scroll,
            self.px(38),
        )
    }

    fn layout(&mut self) {
        let client = client_rect(self.hwnd);
        let area = self.scroll_area();
        self.scroll = area.offset;
        let left = self.px(RAIL);
        let top = self.px(HEADER);
        unsafe {
            let _ = SetWindowPos(
                self.body,
                None,
                left,
                top,
                (client.right - left - self.px(20)).max(1),
                area.view,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        for widget in &self.controls {
            let [x, y, w, h] = widget.pos;
            let x = self.px(x) + if x < 0 { client.right } else { 0 };
            let w = if w <= 0 {
                (client.right - x - self.px(24 - w)).max(1)
            } else {
                self.px(w)
            };
            let (mut x, mut y) = if widget.page.is_some() {
                (x - left, self.px(y) - top - self.scroll)
            } else {
                (x, self.px(y))
            };
            let (mut w, mut h) = (w, self.px(h));
            if matches!(widget.kind, Kind::Edit | Kind::Path) {
                x += self.px(8);
                y += self.px(4);
                w = (w - self.px(16)).max(1);
                h -= self.px(6);
            }
            let show = widget.page.is_none_or(|page| page == self.page)
                && (self.enhancement_open
                    || !FEATURES[1..].iter().any(|(id, ..)| widget.id == Some(*id)));
            unsafe {
                let _ = SetWindowPos(
                    widget.hwnd,
                    None,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER
                        | SWP_NOACTIVATE
                        | if show { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW },
                );
            }
        }
        repaint(self.body);
        repaint(self.hwnd);
    }

    fn scroll_to(&mut self, offset: i32) {
        let target = offset.clamp(0, self.scroll_area().limit());
        if self.scroll != target {
            self.scroll = target;
            self.layout();
        }
    }

    fn child(&self, id: Id) -> HWND {
        self.controls
            .iter()
            .find(|item| item.id == Some(id))
            .expect("设置控件已创建")
            .hwnd
    }

    fn text(&self, id: Id, value: &str) {
        let value = utf16(value);
        unsafe {
            let _ = SetWindowTextW(self.child(id), PCWSTR(value.as_ptr()));
        }
    }

    fn text_if_changed(&self, id: Id, value: &str) {
        if read_text(self.child(id)) != value {
            self.text(id, value);
        }
    }

    fn send(&self, id: Id, message: u32, w: usize, l: isize) -> isize {
        unsafe { SendMessageW(self.child(id), message, Some(WPARAM(w)), Some(LPARAM(l))).0 }
    }

    fn enable(&self, id: Id, enabled: bool) {
        unsafe {
            let _ = EnableWindow(self.child(id), enabled);
        }
    }

    fn combo(
        &mut self,
        id: Id,
        items: Vec<(Command, String, bool)>,
        enabled: bool,
        unavailable: &str,
    ) {
        let old = self
            .choices
            .iter()
            .find(|(key, _)| *key == id)
            .unwrap()
            .1
            .unavailable;
        let placeholder = items.is_empty() || !items.iter().any(|item| item.2);
        let changed = {
            let choices = &self.choices.iter().find(|(key, _)| *key == id).unwrap().1;
            choices.items != items || old != placeholder || self.send(id, CB_GETCOUNT, 0, 0) == 0
        };
        if changed {
            self.send(id, CB_RESETCONTENT, 0, 0);
            if placeholder {
                let label = utf16(unavailable);
                self.send(id, CB_ADDSTRING, 0, label.as_ptr() as isize);
            }
            for (_, label, _) in &items {
                let label = utf16(label);
                self.send(id, CB_ADDSTRING, 0, label.as_ptr() as isize);
            }
            let selected = items
                .iter()
                .position(|item| item.2)
                .map_or(0, |slot| slot + usize::from(placeholder));
            self.send(id, CB_SETCURSEL, selected, 0);
        }
        self.enable(id, enabled && !items.is_empty());
        self.choices
            .iter_mut()
            .find(|(key, _)| *key == id)
            .unwrap()
            .1 = Choices {
            items,
            unavailable: placeholder,
        };
    }

    fn pressure_value(&self) -> u8 {
        self.send(Id::Pressure, TBM_GETPOS, 0, 0).clamp(0, 100) as u8
    }

    fn update_pressure(&mut self, value: u8) {
        if self.ink_pressure != Some(value) {
            self.ink_pressure = Some(value);
            self.send(Id::Pressure, TBM_SETPOS, 1, isize::from(value));
            self.text(Id::PressureValue, &format!("{value}%"));
        }
    }

    fn select_prediction(&self, mode: PredictionMode) {
        for (id, choice, _) in MODES {
            self.send(id, BM_SETCHECK, usize::from(choice == mode), 0);
        }
        for (slider, _, _, _) in WEIGHTS {
            self.enable(slider, mode == PredictionMode::Adaptive);
        }
    }

    fn show_prediction(&self, value: PredictionSettings) {
        self.select_prediction(value.mode);
        let weights = [
            value.speed,
            value.acceleration,
            value.turn_rate,
            value.turn_acceleration,
        ];
        for ((slider, label, _, _), weight) in WEIGHTS.into_iter().zip(weights) {
            let weight = weight.min(200);
            self.send(slider, TBM_SETPOS, 1, isize::from(weight));
            self.text(label, &format!("{weight}%"));
        }
    }

    fn update_prediction(&mut self, value: PredictionSettings) {
        // 摄像头状态刷新时保留尚未点击“应用”的修改。
        if self.prediction != Some(value) {
            self.prediction = Some(value);
            self.show_prediction(value);
        }
    }

    fn prediction_value(&self) -> PredictionSettings {
        let mode = MODES
            .into_iter()
            .find(|(id, _, _)| self.send(*id, BM_GETCHECK, 0, 0) != 0)
            .map(|(_, mode, _)| mode)
            .unwrap_or_default();
        let [speed, acceleration, turn_rate, turn_acceleration] =
            WEIGHTS.map(|(id, _, _, _)| self.send(id, TBM_GETPOS, 0, 0).clamp(0, 200) as u8);
        PredictionSettings {
            mode,
            speed,
            acceleration,
            turn_rate,
            turn_acceleration,
        }
    }

    fn update_enhancement(&mut self, mut options: crate::enhance::Options) {
        for (id, feature, _) in FEATURES {
            self.send(id, BM_SETCHECK, usize::from(*options.switch(feature)), 0);
        }
        if self.enhancement_open != options.enabled {
            self.enhancement_open = options.enabled;
            self.layout();
        }
    }
    fn update_learning(
        &self,
        settings: &crate::storage::SoftwareFocusSettings,
        focus: FocusDisplay,
    ) {
        self.send(
            Id::PredictFocus,
            BM_SETCHECK,
            usize::from(settings.predictive),
            0,
        );
        self.send(
            Id::LearnFocus,
            BM_SETCHECK,
            usize::from(settings.learning),
            0,
        );
        let (confirmed, total) = focus.progress.unwrap_or_default();
        self.enable(Id::ClearLearned, focus.calibration_available && total > 0);
        let hint = if !settings.enabled {
            "需启用软件对焦。"
        } else if !settings.learning {
            "开启学习后，从正常对焦中收集曲线。"
        } else if !settings.predictive {
            "开启两帧估焦可使用已验证的曲线。"
        } else {
            "同一位置两次学习结果一致后用于估焦。"
        };
        let text = if focus.progress.is_some() {
            format!("当前设备及分辨率　已验证 {confirmed} / {total} 个焦点。\n{hint}")
        } else {
            "连接摄像头后显示学习进度。".into()
        };
        self.text_if_changed(Id::LearnStatus, &text);
    }

    fn update_focus(&mut self, focus: FocusDisplay) {
        let state = focus.state;
        let range = state.and_then(|state| state.range);
        let mode = state.and_then(|state| state.mode);
        let editable = self.camera_open
            && !focus.pending
            && mode == Some(FocusMode::Manual)
            && range.is_some_and(|range| range.manual && range.max > range.min);
        self.enable(
            Id::Auto,
            self.camera_open
                && !focus.pending
                && state.is_some()
                && range.is_none_or(|range| range.auto),
        );
        self.enable(
            Id::Lock,
            self.camera_open
                && !focus.pending
                && state.is_some()
                && range.is_none_or(|range| range.manual),
        );
        self.enable(Id::Refresh, self.camera_open && !focus.pending);
        self.enable(
            Id::SaveCalibration,
            editable
                && focus.calibration_available
                && focus.experimental
                && !focus.failed
                && state.is_some_and(|state| state.matches_manual(state.value)),
        );
        for id in [Id::Value, Id::Slider, Id::Apply] {
            self.enable(id, editable);
        }
        self.enable(
            Id::Fit,
            editable && focus.experimental && focus.calibration_available && !focus.failed,
        );
        self.enable(Id::Recall, editable && focus.calibration_available);
        self.enable(
            Id::CompareDesk,
            self.camera_open && focus.desk_enabled && focus.desk_saved,
        );
        self.enable(Id::Desk, self.camera_open && focus.desk_enabled);
        self.enable(
            Id::DeskReset,
            self.camera_open && focus.desk_enabled && focus.desk_saved,
        );
        self.text_if_changed(
            Id::DeskStatus,
            if focus.desk_status.is_empty() {
                "适用于 SC07E、SC07F 和 SC13。"
            } else {
                focus.desk_status
            },
        );
        if self.focus == Some(focus) {
            return;
        }
        self.focus = Some(focus);
        self.send(
            Id::SoftwareFocus,
            BM_SETCHECK,
            usize::from(focus.experimental),
            0,
        );
        let calibration = if !focus.experimental {
            "启用后可标定常用纸面高度。".into()
        } else if let Some(value) = focus.saved_position {
            format!("已保存焦点 {value}，摄像头打开时自动恢复。")
        } else if self.camera_open {
            "可手动保存清晰焦点，也可开启自动学习。".into()
        } else {
            "连接摄像头并返回直播后可标定。".into()
        };
        self.text(Id::CalibrationStatus, &calibration);
        self.send(
            Id::Auto,
            BM_SETCHECK,
            usize::from(mode == Some(FocusMode::Auto)),
            0,
        );
        self.send(
            Id::Lock,
            BM_SETCHECK,
            usize::from(mode == Some(FocusMode::Manual)),
            0,
        );
        if let Some(state) = state {
            self.text(Id::Value, &state.value.to_string());
            if let Some(range) = range {
                self.send(Id::Slider, TBM_SETRANGEMIN, 0, range.min as isize);
                self.send(Id::Slider, TBM_SETRANGEMAX, 1, range.max as isize);
                self.send(Id::Slider, TBM_SETLINESIZE, 0, range.step as isize);
                self.send(Id::Slider, TBM_SETPOS, 1, state.value as isize);
            }
        } else {
            self.text(Id::Value, "");
        }
        let mut status = match state {
            Some(state) => format!("驱动当前值  {}", state.value),
            None if self.camera_open => "设备未返回对焦状态".into(),
            None => "连接摄像头并返回直播后可调焦".into(),
        };
        if let Some(range) = range.filter(|range| range.manual) {
            status.push_str(&format!(
                "    范围 {}–{}，步长 {}",
                range.min, range.max, range.step
            ));
        }
        if focus.pending {
            status.push_str("\n正在读取驱动状态…");
        } else if focus.failed {
            status.push_str("\n本次对焦指令未完成，请检查设备或重新读取。");
        }
        self.text(Id::Status, &status);
    }

    fn command(&self, id: u16, notification: u16) -> Option<Action> {
        for (key, choices) in &self.choices {
            if *key as u16 == id && notification == CBN_SELCHANGE as u16 {
                let selected = usize::try_from(self.send(*key, CB_GETCURSEL, 0, 0)).ok()?;
                let index = selected.checked_sub(usize::from(choices.unavailable))?;
                return choices.items.get(index).map(|item| Action::Command(item.0));
            }
        }
        if notification != BN_CLICKED as u16 {
            return None;
        }
        for (key, feature, _) in FEATURES {
            if id == key as u16 {
                return Some(Action::Enhance(
                    feature,
                    self.send(key, BM_GETCHECK, 0, 0) != 0,
                ));
            }
        }
        for (button, mode, _) in MODES {
            if id == button as u16 {
                self.select_prediction(mode);
                return None;
            }
        }
        Some(match id {
            id if id == Id::ResetPrediction as u16 => {
                self.show_prediction(PredictionSettings::default());
                return None;
            }
            id if id == Id::ApplyPrediction as u16 => Action::Prediction(self.prediction_value()),
            id if id == Id::Auto as u16 => Action::Focus(FocusCommand::Auto),
            id if id == Id::Lock as u16 => Action::Focus(FocusCommand::Lock),
            id if id == Id::Refresh as u16 => Action::Focus(FocusCommand::Read),
            id if id == Id::SteadyInk as u16 => {
                Action::SteadyInk(self.send(Id::SteadyInk, BM_GETCHECK, 0, 0) != 0)
            }
            id if id == Id::Denoise as u16 => Action::Command(Command::SetAutoDenoise(
                self.send(Id::Denoise, BM_GETCHECK, 0, 0) != 0,
            )),
            id if id == Id::SoftwareFocus as u16 => Action::FocusSetting(FocusChange::Enabled(
                self.send(Id::SoftwareFocus, BM_GETCHECK, 0, 0) != 0,
            )),
            id if id == Id::PredictFocus as u16 => Action::FocusSetting(FocusChange::Predictive(
                self.send(Id::PredictFocus, BM_GETCHECK, 0, 0) != 0,
            )),
            id if id == Id::LearnFocus as u16 => Action::FocusSetting(FocusChange::Learning(
                self.send(Id::LearnFocus, BM_GETCHECK, 0, 0) != 0,
            )),
            id if id == Id::ClearLearned as u16 => {
                Action::Calibration(CalibrationAction::ClearLearned)
            }
            id if id == Id::CompareDesk as u16 => {
                Action::Calibration(CalibrationAction::CompareDesk)
            }
            id if id == Id::ResetFit as u16 => {
                Action::Calibration(CalibrationAction::Distance(None))
            }
            id if id == Id::Fit as u16 || id == Id::Recall as u16 => {
                let Some(cm) = read_text(self.child(Id::Distance))
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|cm| (5..=200).contains(cm))
                else {
                    self.text(Id::Points, "请输入 5 至 200 之间的整数厘米数。");
                    return None;
                };
                if id == Id::Recall as u16 {
                    Action::Calibration(CalibrationAction::Recall(cm))
                } else {
                    Action::Calibration(CalibrationAction::Distance(Some(cm)))
                }
            }
            id if id == Id::SaveCalibration as u16 => {
                Action::Calibration(CalibrationAction::SaveCalibration)
            }
            id if id == Id::Desk as u16 => Action::Calibration(CalibrationAction::Desk(false)),
            id if id == Id::DeskReset as u16 => Action::Calibration(CalibrationAction::Desk(true)),
            id if id == Id::ApplyPressure as u16 => Action::InkPressure(self.pressure_value()),
            id if id == Id::Apply as u16 => {
                let Ok(value) = read_text(self.child(Id::Value)).trim().parse::<i32>() else {
                    self.text(Id::Status, "请输入整数焦点值。");
                    return None;
                };
                Action::Focus(FocusCommand::Manual(value))
            }
            id if id == Id::OpenPhotos as u16 => Action::Command(Command::OpenPhotoFolder),
            id if id == Id::ChangePhotos as u16 => Action::Command(Command::ChangePhotoFolder),
            id if id == Id::OpenData as u16 => Action::Command(Command::OpenDataFolder),
            _ => return None,
        })
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            delete_font(self.font);
            delete_font(self.heading_font);
        }
    }
}

unsafe fn delete_font(font: HFONT) {
    if !font.is_invalid() {
        unsafe {
            let _ = DeleteObject(font.into());
        }
    }
}

fn read_text(hwnd: HWND) -> String {
    unsafe {
        let mut buffer = vec![0; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
        let len = GetWindowTextW(hwnd, &mut buffer).max(0) as usize;
        String::from_utf16_lossy(&buffer[..len])
    }
}

fn solid(hdc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let _ = FillRect(hdc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn send_action(owner: HWND, action: Action) {
    ACTIONS.with(|queue| queue.borrow_mut().push_back(action));
    if unsafe { PostMessageW(Some(owner), MESSAGE, WPARAM(0), LPARAM(0)) }.is_err() {
        ACTIONS.with(|queue| {
            queue.borrow_mut().pop_back();
        });
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCALCSIZE => LRESULT(0),
            WM_NCHITTEST => style::hit_test(hwnd, lp),
            WM_PRINTCLIENT if wp.0 != 0 => {
                with_window(|w| style::frame(w, HDC(wp.0 as *mut _)));
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                style::paint(hwnd, |dc| with_window(|w| style::frame(w, dc)));
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
                style::label(HDC(wp.0 as *mut _), HWND(lp.0 as *mut _))
            }
            WM_DRAWITEM if lp.0 != 0 => {
                let item = &*(lp.0 as *const DRAWITEMSTRUCT);
                let index = item.CtlID.wrapping_sub(Id::CameraTab as u32) as usize;
                if let Some((page, name)) = Page::ALL.get(index) {
                    with_window(|w| style::navigation(w, item, *page, name));
                    return LRESULT(1);
                }
                LRESULT(0)
            }
            WM_SIZE => {
                with_window(Window::layout);
                LRESULT(0)
            }
            WM_GETMINMAXINFO if lp.0 != 0 => {
                let dpi = crate::win_compat::window_dpi(hwnd) as i32;
                let info = &mut *(lp.0 as *mut MINMAXINFO);
                info.ptMinTrackSize.x = 592 * dpi / 96;
                info.ptMinTrackSize.y = 348 * dpi / 96;
                LRESULT(0)
            }
            WM_DPICHANGED if lp.0 != 0 => {
                with_window(|window| {
                    window.dpi = (wp.0 & 0xffff) as u32;
                    window.fonts();
                });
                let rect = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                with_window(Window::layout);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = style::point(lp);
                let mut drag = false;
                with_window(|w| {
                    let area = w.scroll_area();
                    let pos = y - w.px(HEADER);
                    if x < client_rect(hwnd).right - w.px(20) || pos < 0 || area.limit() == 0 {
                        return;
                    }
                    let (top, height) = area.thumb();
                    if (top..top + height).contains(&pos) {
                        w.thumb_drag = Some(pos - top);
                        drag = true;
                    } else {
                        w.scroll_to(w.scroll + if pos < top { -area.view } else { area.view });
                    }
                });
                if drag {
                    SetCapture(hwnd);
                    repaint(hwnd);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                with_window(|w| {
                    if let Some(grab) = w.thumb_drag {
                        let top = style::point(lp).1 - w.px(HEADER) - grab;
                        w.scroll_to(w.scroll_area().offset_at(top));
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                with_window(|w| w.thumb_drag = None);
                if msg == WM_LBUTTONUP && GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
                repaint(hwnd);
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = (wp.0 >> 16) as i16 as i32;
                with_window(|w| w.scroll_to(w.scroll - delta * w.px(68) / 120));
                LRESULT(0)
            }
            WM_HSCROLL => {
                with_window(|window| {
                    if lp.0 == window.child(Id::Slider).0 as isize {
                        let value = window.send(Id::Slider, TBM_GETPOS, 0, 0) as i32;
                        if let Some(range) = window
                            .focus
                            .and_then(|focus| focus.state)
                            .and_then(|state| state.range)
                        {
                            window.text(Id::Value, &range.align(value).to_string());
                        }
                    } else if lp.0 == window.child(Id::Pressure).0 as isize {
                        window.text(Id::PressureValue, &format!("{}%", window.pressure_value()));
                    } else if let Some((slider, value, _, _)) = WEIGHTS
                        .into_iter()
                        .find(|(id, _, _, _)| lp.0 == window.child(*id).0 as isize)
                    {
                        window.text(
                            value,
                            &format!("{}%", window.send(slider, TBM_GETPOS, 0, 0)),
                        );
                    }
                });
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = wp.0 as u16;
                let notification = (wp.0 >> 16) as u16;
                if id == Id::Close as u16 && notification == BN_CLICKED as u16 {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    return LRESULT(0);
                }
                let index = id.wrapping_sub(Id::CameraTab as u16) as usize;
                if notification == BN_CLICKED as u16
                    && let Some((page, _)) = Page::ALL.get(index)
                {
                    select_page(hwnd, *page);
                    with_window(|window| {
                        if *page == Page::Camera
                            && window.camera_open
                            && window.focus.is_none_or(|focus| !focus.pending)
                        {
                            send_action(window.owner, Action::Focus(FocusCommand::Read));
                        }
                    });
                } else {
                    with_window(|window| {
                        if let Some(action) = window.command(id, notification) {
                            send_action(window.owner, action);
                        }
                    });
                }
                LRESULT(0)
            }
            WM_NCDESTROY => {
                WINDOW.with(|slot| {
                    slot.borrow_mut().take();
                });
                ACTIONS.with(|queue| queue.borrow_mut().clear());
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_thumb_matches_both_ends_and_clamps() {
        for scale in [96, 120, 144, 192] {
            let px = |v| v * scale / 96;
            let area = Scroll::new(px(500), px(1080), 0, px(38));
            let (start, size) = area.thumb();
            assert_eq!(start, 0);
            assert_eq!(area.offset_at(-5), 0);
            assert_eq!(area.offset_at(area.view - size), area.limit());
            let bottom = Scroll::new(area.view, px(1080), i32::MAX, px(38));
            assert_eq!(bottom.thumb().0 + size, area.view);
            assert_eq!(Scroll::new(px(600), px(300), px(400), px(38)).offset, 0);
        }
    }

    #[test]
    fn settings_header_stays_fixed_and_controls_forward_actions() -> Result<()> {
        use crate::device_control::FocusRange;
        struct TestOwner(HWND);
        impl Drop for TestOwner {
            fn drop(&mut self) {
                // 断言失败也在测试线程退出、线程局部状态销毁之前关闭窗口。
                close();
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let owner = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1600,
                1200,
                None,
                None,
                None,
                None,
            )?
        };
        let _guard = TestOwner(owner);
        let hwnd = create(owner, Page::Camera)?;
        let mut model = Model::new(crate::theme::Metrics::BASE);
        model.cameras = vec![(0, "SC06".into())];
        model.current_camera = Some(0);
        model.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
        model.current_resolution = Some((1920, 1080));
        model.storage_path = r"C:\EasiCam\Photos".into();
        model.prefer_high_frame_rate = true;
        let focus = FocusDisplay {
            state: Some(FocusState {
                mode: Some(FocusMode::Auto),
                value: 9,
                range: Some(FocusRange {
                    min: 0,
                    max: 64,
                    step: 1,
                    auto: true,
                    manual: true,
                }),
            }),
            experimental: true,
            ..Default::default()
        };
        sync(
            &model,
            r"C:\EasiCam\Data",
            focus,
            &crate::storage::Settings::default(),
            "",
        );
        let mut body = HWND::default();
        with_window(|w| {
            body = w.body;
            assert_eq!(read_text(w.child(Id::Value)), "9");
            assert_eq!(read_text(w.child(Id::Photos)), model.storage_path);
            assert_eq!(read_text(w.child(Id::Data)), r"C:\EasiCam\Data");
            let rect = |w: &Window, id| {
                let mut r = RECT::default();
                unsafe {
                    GetWindowRect(w.child(id), &mut r).unwrap();
                }
                r
            };
            let header = rect(w, Id::Heading);
            let rail = rect(w, Id::CameraTab);
            let camera = rect(w, Id::Camera);
            assert!(rect(w, Id::Resolution).right < rect(w, Id::Rate).left);
            w.scroll_to(i32::MAX);
            assert_eq!(header, rect(w, Id::Heading));
            assert_eq!(rail, rect(w, Id::CameraTab));
            assert!(rect(w, Id::Camera).top < camera.top);
            let mut viewport = RECT::default();
            unsafe {
                GetWindowRect(w.body, &mut viewport).unwrap();
            }
            assert!(rect(w, Id::Points).bottom <= viewport.bottom);
        });
        for ((page, _), name) in
            Page::ALL
                .into_iter()
                .zip(["camera", "capture", "display", "prediction", "files"])
        {
            select_page(hwnd, page);
            with_window(|w| assert_eq!(w.scroll, 0));
            if let Some(dir) = std::env::var_os("EASICAM_SETTINGS_SHOTS") {
                println!("生成设置预览 {name}");
                std::fs::create_dir_all(&dir).unwrap();
                snapshot(
                    hwnd,
                    &std::path::PathBuf::from(dir).join(format!("{name}.png")),
                );
            }
        }
        select_page(hwnd, Page::Camera);
        unsafe {
            SendMessageW(body, WM_COMMAND, Some(WPARAM(Id::Refresh as usize)), None);
            assert!(matches!(
                take_actions().pop_front(),
                Some(Action::Focus(FocusCommand::Read))
            ));
        }
        Ok(())
    }

    // 仅把测试构造的隐藏窗口绘制到内存位图，不读取桌面或外部图像。
    fn snapshot(hwnd: HWND, path: &std::path::Path) {
        let r = client_rect(hwnd);
        let (w, h) = (r.right, r.bottom);
        assert!((1..=4096).contains(&w) && (1..=4096).contains(&h));
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        unsafe {
            let screen = GetDC(Some(hwnd));
            let dc = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, w, h);
            ReleaseDC(Some(hwnd), screen);
            assert!(!bitmap.is_invalid() && !dc.is_invalid());
            let old = SelectObject(dc, bitmap.into());
            solid(dc, &r, COLORREF(0x00ffffff));
            SendMessageW(
                hwnd,
                WM_PRINT,
                Some(WPARAM(dc.0 as usize)),
                Some(LPARAM((PRF_CLIENT | PRF_CHILDREN) as isize)),
            );
            SelectObject(dc, old);
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            // 32 位整行无需填充，缓冲区恰好容纳 h 行，位图已从 DC 取出。
            let lines = GetDIBits(
                dc,
                bitmap,
                0,
                h as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            assert_eq!(lines, h);
        }
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        image::save_buffer(
            path,
            &pixels,
            w as u32,
            h as u32,
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
    }

    // 使用隐藏的原生窗口，验证 Win32 控件的实际读写。
    fn test_window(page: Page) -> Result<Window> {
        let instance = unsafe { GetModuleHandleW(None)? }.into();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                680,
                540,
                None,
                None,
                Some(instance),
                None,
            )?
        };
        Window::new(hwnd, hwnd, page, instance)
    }

    #[test]
    fn learning_shows_device_progress_and_separates_the_two_clear_actions() -> Result<()> {
        let window = test_window(Page::Camera)?;
        let mut settings = crate::storage::SoftwareFocusSettings::default();
        let click = |id: Id| window.command(id as u16, BN_CLICKED as u16);
        let can_clear = || unsafe { GetWindowLongW(window.child(Id::ClearLearned), GWL_STYLE) } as u32 & WS_DISABLED.0 == 0;
        window.update_learning(&settings, FocusDisplay::default());
        assert!(!can_clear());
        assert!(matches!(
            click(Id::LearnFocus),
            Some(Action::FocusSetting(FocusChange::Learning(false)))
        ));

        settings.apply(&FocusChange::Enabled(true));
        settings.apply(&FocusChange::Learning(true));
        let mut display = FocusDisplay {
            progress: Some((1, 2)),
            calibration_available: true,
            ..Default::default()
        };
        window.update_learning(&settings, display);
        assert!(can_clear());
        assert!(read_text(window.child(Id::LearnStatus)).contains("1 / 2"));
        assert!(matches!(
            click(Id::LearnFocus),
            Some(Action::FocusSetting(FocusChange::Learning(true)))
        ));
        assert!(matches!(
            click(Id::PredictFocus),
            Some(Action::FocusSetting(FocusChange::Predictive(false)))
        ));
        assert!(matches!(
            click(Id::ClearLearned),
            Some(Action::Calibration(CalibrationAction::ClearLearned))
        ));
        assert!(matches!(
            click(Id::ResetFit),
            Some(Action::Calibration(CalibrationAction::Distance(None)))
        ));

        display.calibration_available = false;
        window.update_learning(&settings, display);
        assert!(!can_clear());
        display.calibration_available = true;
        display.progress = Some((0, 0));
        window.update_learning(&settings, display);
        assert!(!can_clear());
        unsafe { DestroyWindow(window.hwnd) }
    }

    #[test]
    fn enhancement_switch_keeps_choices_and_collapses_children() -> Result<()> {
        let mut window = test_window(Page::Capture)?;
        window.layout();
        for enabled in [false, true, false] {
            let mut options = crate::enhance::Options {
                enabled,
                shadow: true,
                ..Default::default()
            };
            window.update_enhancement(options);
            for (id, f, _) in FEATURES {
                let visible = unsafe { GetWindowLongW(window.child(id), GWL_STYLE) } as u32
                    & WS_VISIBLE.0
                    != 0;
                assert_eq!(visible, enabled || f == Feature::Master);
                assert!(
                    matches!(window.command(id as u16,BN_CLICKED as u16),Some(Action::Enhance(g,on)) if g==f && on==*options.switch(f))
                );
            }
        }
        unsafe { DestroyWindow(window.hwnd) }
    }

    #[test]
    fn prediction_controls_preserve_drafts_and_apply_all_four_weights() -> Result<()> {
        let mut window = test_window(Page::Prediction)?;
        let original = PredictionSettings {
            mode: PredictionMode::Fixed,
            ..Default::default()
        };
        window.update_prediction(original);
        assert_eq!(window.prediction_value(), original);
        let click = |window: &Window, id: Id| window.command(id as u16, BN_CLICKED as u16);
        assert!(click(&window, Id::Adaptive).is_none());
        for ((slider, _, _, _), weight) in WEIGHTS.into_iter().zip([0, 63, 147, 200]) {
            window.send(slider, TBM_SETPOS, 1, weight);
        }
        window.update_prediction(original);
        let Some(Action::Prediction(value)) = click(&window, Id::ApplyPrediction) else {
            panic!("没有提交笔尖设置");
        };
        assert_eq!(
            value,
            PredictionSettings {
                mode: PredictionMode::Adaptive,
                speed: 0,
                acceleration: 63,
                turn_rate: 147,
                turn_acceleration: 200,
            }
        );
        window.update_prediction(value);
        assert!(click(&window, Id::Off).is_none());
        assert_eq!(
            window.prediction_value(),
            PredictionSettings {
                mode: PredictionMode::Off,
                ..value
            }
        );
        assert!(click(&window, Id::ResetPrediction).is_none());
        assert_eq!(window.prediction_value(), PredictionSettings::default());
        unsafe { DestroyWindow(window.hwnd) }
    }
}
