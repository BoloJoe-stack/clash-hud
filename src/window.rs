//! 主窗口：win32 无边框圆角置顶小窗 + Direct2D/DirectWrite 绘制 + 拖拽 + 托盘交互。
//!
//! 布局（逻辑 DIP，窗口基准 260×96，按窗口 DPI 缩放为物理像素）：
//! - 第一行：节点名（左，过长截断省略）+ 延迟（右）+ 右上角关闭 ×；
//! - 第二行：三个开关胶囊「自动切换」「系统代理」「Clash」；
//! - 第三行：状态文字（过长截断省略）。
//!
//! 拖动区：除开关与 × 之外的空白处。按住 → 记录光标与窗口偏移 → WM_MOUSEMOVE 里 SetWindowPos。
//! 点 × 只隐藏到托盘；进程退出只由托盘右键菜单「退出」触发。

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;

use windows::core::{w, PCWSTR};
use windows_numerics::Vector2;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1StrokeStyle,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, DeleteObject, EndPaint, InvalidateRect, ScreenToClient,
    SetWindowRgn, HBRUSH, HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetClientRect,
    GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowRect, IsWindow, IsWindowVisible, LoadCursorW,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetCursor, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, SystemParametersInfoW, TrackPopupMenu, TranslateMessage,
    CREATESTRUCTW, GWLP_USERDATA, HCURSOR, HICON,
    HTCLIENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND,
    MF_SEPARATOR, MF_STRING, MSG, SPI_GETWORKAREA,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WNDCLASSEXW,
    WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ENDSESSION,
    WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCCREATE, WM_NCDESTROY, WM_NULL, WM_PAINT,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE,
    WS_EX_TOPMOST, WS_POPUP, CS_HREDRAW, CS_VREDRAW,
    SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, ICON_BIG, ICON_SMALL,
    IsIconic, SendMessageW, SW_MINIMIZE, SW_RESTORE,
    WM_SETICON, WS_EX_APPWINDOW, WS_MINIMIZEBOX, WS_SYSMENU,
};

/// `WM_MOUSELEAVE`（windows crate 归在 Win32_UI_Controls 里，这里直接取常量值 0x02A3）。
const WM_MOUSELEAVE: u32 = 0x02A3;

use crate::app::{AppShared, Command, Snapshot, ACTIVATE_MESSAGE_NAME, WM_APP_TRAY, WM_APP_UPDATE};
use crate::config::{self, WindowPos};
use crate::log;
use crate::tray;

pub const LOGICAL_W: f32 = 260.0;
pub const LOGICAL_H: f32 = 96.0;
const CORNER_RADIUS_DIP: f32 = 12.0;

const MENU_ID_SHOW: u32 = 1;
const MENU_ID_EXIT: u32 = 2;

/// 逻辑布局（单位 DIP，原点为窗口客户区左上角）。
#[derive(Clone, Copy, Debug)]
struct RectF {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl RectF {
    const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self { left, top, right, bottom }
    }
    fn width(&self) -> f32 {
        self.right - self.left
    }
    fn height(&self) -> f32 {
        self.bottom - self.top
    }
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

const CLOSE_RECT: RectF = RectF::new(224.0, 6.0, 248.0, 30.0);
const MIN_RECT: RectF = RectF::new(198.0, 6.0, 222.0, 30.0);
const NODE_TEXT_RECT: RectF = RectF::new(14.0, 8.0, 144.0, 32.0);
const DELAY_TEXT_RECT: RectF = RectF::new(148.0, 8.0, 194.0, 32.0);
const AUTO_BTN_RECT: RectF = RectF::new(14.0, 39.0, 92.0, 60.0);
const PROXY_BTN_RECT: RectF = RectF::new(102.0, 39.0, 180.0, 60.0);
const CLASH_BTN_RECT: RectF = RectF::new(190.0, 39.0, 246.0, 60.0);
const STATUS_TEXT_RECT: RectF = RectF::new(14.0, 68.0, 246.0, 86.0);

/// 鼠标命中区域。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    None,
    Close,
    Minimize,
    AutoSwitch,
    ProxySwitch,
    ClashSwitch,
}

/// 逻辑坐标（DIP）命中测试。
pub fn hit_test(x: f32, y: f32) -> Hit {
    if CLOSE_RECT.contains(x, y) {
        Hit::Close
    } else if MIN_RECT.contains(x, y) {
        Hit::Minimize
    } else if AUTO_BTN_RECT.contains(x, y) {
        Hit::AutoSwitch
    } else if PROXY_BTN_RECT.contains(x, y) {
        Hit::ProxySwitch
    } else if CLASH_BTN_RECT.contains(x, y) {
        Hit::ClashSwitch
    } else {
        Hit::None
    }
}

fn hit_enabled(hit: Hit, snap: &Snapshot) -> bool {
    match hit {
        Hit::None => false,
        Hit::Close | Hit::Minimize | Hit::ClashSwitch => true,
        Hit::AutoSwitch => snap.auto_switch_enabled(),
        Hit::ProxySwitch => snap.system_proxy_enabled(),
    }
}

fn scale_dip(value: f32, dpi: u32) -> i32 {
    (value * dpi as f32 / 96.0).round() as i32
}

/// 首次启动默认窗口位置与尺寸（物理像素，按系统 DPI）。
pub fn initial_placement() -> (WindowPos, i32, i32) {
    unsafe {
        let dpi = GetDpiForSystem().max(96);
        let w = scale_dip(LOGICAL_W, dpi);
        let h = scale_dip(LOGICAL_H, dpi);
        (default_pos_for(w, h, dpi), w, h)
    }
}

unsafe fn work_area() -> (i32, i32, i32, i32) {
    let mut rect = RECT::default();
    let ok = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some(&mut rect as *mut RECT as *mut c_void),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )
    .is_ok();
    if ok && rect.right > rect.left && rect.bottom > rect.top {
        (rect.left, rect.top, rect.right, rect.bottom)
    } else {
        (0, 0, GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
    }
}

unsafe fn default_pos_for(width_px: i32, height_px: i32, dpi: u32) -> WindowPos {
    let _ = height_px;
    let (_left, top, right, _bottom) = work_area();
    config::default_window_pos(right, top, width_px, scale_dip(24.0, dpi))
}

/// 保证窗口至少有一部分落在虚拟屏幕内，否则回到默认右上角位置。
unsafe fn sanitize_pos(saved: WindowPos, w: i32, h: i32, dpi: u32) -> WindowPos {
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    let visible_w = (saved.x + w).min(vx + vw) - saved.x.max(vx);
    let visible_h = (saved.y + h).min(vy + vh) - saved.y.max(vy);
    if visible_w >= 60 && visible_h >= 24 {
        saved
    } else {
        default_pos_for(w, h, dpi)
    }
}

/// 圆角：优先用 DWM 抗锯齿圆角（Win11）；失败时退回 1-bit 窗口区域兜底。
unsafe fn apply_round_corners(hwnd: HWND, w: i32, h: i32, dpi: u32) {
    let pref = DWMWCP_ROUND;
    let corner_ok = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &pref as *const DWM_WINDOW_CORNER_PREFERENCE as *const c_void,
        size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
    )
    .is_ok();
    // 去掉无边框窗口的 1px 描边（DWMWA_COLOR_NONE）。
    let border_none: u32 = DWMWA_COLOR_NONE;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &border_none as *const u32 as *const c_void,
        size_of::<u32>() as u32,
    );
    if !corner_ok {
        let radius = scale_dip(CORNER_RADIUS_DIP, dpi).max(1);
        let hrgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, radius * 2, radius * 2);
        if !hrgn.0.is_null() {
            if SetWindowRgn(hwnd, Some(hrgn), true) == 0 {
                let _ = DeleteObject(HGDIOBJ(hrgn.0));
            }
        }
    }
}

fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

// ---------------------------------------------------------------------------
// Direct2D / DirectWrite 渲染
// ---------------------------------------------------------------------------

struct Renderer {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    rt: Option<ID2D1HwndRenderTarget>,
    dpi: u32,
    node_fmt: IDWriteTextFormat,
    delay_fmt: IDWriteTextFormat,
    btn_fmt: IDWriteTextFormat,
    status_fmt: IDWriteTextFormat,
}

impl Renderer {
    fn new(dpi: u32) -> windows::core::Result<Self> {
        let d2d: ID2D1Factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?;
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;

        let node_fmt = make_format(
            &dwrite,
            14.0,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let delay_fmt = make_format(
            &dwrite,
            12.0,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
        )?;
        let btn_fmt = make_format(
            &dwrite,
            10.5,
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        // 状态行需要完整容纳「请在 Clash Verge 打开外部控制（127.0.0.1:9097）」提示
        let status_fmt = make_format(
            &dwrite,
            9.5,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;

        Ok(Self {
            d2d,
            dwrite,
            rt: None,
            dpi: dpi.max(96),
            node_fmt,
            delay_fmt,
            btn_fmt,
            status_fmt,
        })
    }

    fn set_dpi(&mut self, dpi: u32) {
        self.dpi = dpi.max(96);
        // 渲染目标按新 DPI 重建
        self.rt = None;
    }

    fn render(&mut self, hwnd: HWND, snap: &Snapshot, hover: Option<Hit>) {
        unsafe {
            let mut crect = RECT::default();
            if GetClientRect(hwnd, &mut crect).is_err() {
                return;
            }
            let pw = (crect.right - crect.left).max(1) as u32;
            let ph = (crect.bottom - crect.top).max(1) as u32;

            if self.rt.is_none() {
                let props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_IGNORE,
                    },
                    dpiX: self.dpi as f32,
                    dpiY: self.dpi as f32,
                    usage: D2D1_RENDER_TARGET_USAGE_NONE,
                    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                };
                let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                    hwnd,
                    pixelSize: D2D_SIZE_U { width: pw, height: ph },
                    presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                };
                match self.d2d.CreateHwndRenderTarget(&props, &hwnd_props) {
                    Ok(rt) => self.rt = Some(rt),
                    Err(err) => {
                        log::warn(&format!("创建 Direct2D 渲染目标失败: {err}"));
                        return;
                    }
                }
            }

            if let Some(rt) = self.rt.as_ref() {
                let size = rt.GetSize();
                let want_w = pw as f32 * 96.0 / self.dpi as f32;
                let want_h = ph as f32 * 96.0 / self.dpi as f32;
                if (size.width - want_w).abs() > 0.5 || (size.height - want_h).abs() > 0.5 {
                    let _ = rt.Resize(&D2D_SIZE_U { width: pw, height: ph });
                }
                rt.SetDpi(self.dpi as f32, self.dpi as f32);
            }

            let result = self.draw_frame(snap, hover);
            if result.is_err() {
                // 设备丢失等：丢弃渲染目标，下次重绘时重建
                self.rt = None;
            }
        }
    }

    fn draw_frame(&self, snap: &Snapshot, hover: Option<Hit>) -> windows::core::Result<()> {
        let Some(rt) = self.rt.as_ref() else {
            return Ok(());
        };
        unsafe {
            rt.BeginDraw();

            let white = col(255, 255, 255);
            rt.Clear(Some(&white));

            // 第一行：节点名 + 延迟
            let node_text = if snap.node_name.trim().is_empty() {
                "--"
            } else {
                snap.node_name.as_str()
            };
            draw_text(
                &self.dwrite,
                rt,
                node_text,
                &self.node_fmt,
                &NODE_TEXT_RECT,
                col(31, 35, 40),
            );

            let delay_text = match snap.delay_ms {
                Some(ms) => format!("{ms} ms"),
                None => "--".to_string(),
            };
            let delay_color = if snap.delay_ms.is_some() {
                col(31, 35, 40)
            } else {
                col(140, 149, 159)
            };
            draw_text(
                &self.dwrite,
                rt,
                &delay_text,
                &self.delay_fmt,
                &DELAY_TEXT_RECT,
                delay_color,
            );

            // 右上角最小化 —
            let min_hover = hover == Some(Hit::Minimize);
            if min_hover {
                fill_round(rt, &MIN_RECT, 6.0, col(241, 243, 245));
            }
            let mx = (MIN_RECT.left + MIN_RECT.right) / 2.0;
            let my = (MIN_RECT.top + MIN_RECT.bottom) / 2.0;
            let min_color = if min_hover { col(31, 35, 40) } else { col(140, 149, 159) };
            if let Ok(brush) = rt.CreateSolidColorBrush(&min_color, None) {
                let _ = rt.DrawLine(
                    Vector2 { X: mx - 4.2, Y: my },
                    Vector2 { X: mx + 4.2, Y: my },
                    &brush,
                    1.5,
                    None::<&ID2D1StrokeStyle>,
                );
            }

            // 右上角关闭 ×
            let close_hover = hover == Some(Hit::Close);
            if close_hover {
                fill_round(rt, &CLOSE_RECT, 6.0, col(241, 243, 245));
            }
            let cx = (CLOSE_RECT.left + CLOSE_RECT.right) / 2.0;
            let cy = (CLOSE_RECT.top + CLOSE_RECT.bottom) / 2.0;
            let arm = 4.2;
            let x_color = if close_hover { col(31, 35, 40) } else { col(140, 149, 159) };
            if let Ok(brush) = rt.CreateSolidColorBrush(&x_color, None) {
                let _ = rt.DrawLine(
                    Vector2 { X: cx - arm, Y: cy - arm },
                    Vector2 { X: cx + arm, Y: cy + arm },
                    &brush,
                    1.5,
                    None::<&ID2D1StrokeStyle>,
                );
                let _ = rt.DrawLine(
                    Vector2 { X: cx - arm, Y: cy + arm },
                    Vector2 { X: cx + arm, Y: cy - arm },
                    &brush,
                    1.5,
                    None::<&ID2D1StrokeStyle>,
                );
            }

            // 第二行：三个开关
            let auto_enabled = snap.auto_switch_enabled();
            draw_button(
                rt,
                &self.dwrite,
                &self.btn_fmt,
                &AUTO_BTN_RECT,
                "自动切换",
                snap.auto_switch,
                auto_enabled,
                hover == Some(Hit::AutoSwitch) && auto_enabled,
            );

            let proxy_enabled = snap.system_proxy_enabled();
            draw_button(
                rt,
                &self.dwrite,
                &self.btn_fmt,
                &PROXY_BTN_RECT,
                "系统代理",
                snap.system_proxy,
                proxy_enabled,
                hover == Some(Hit::ProxySwitch) && proxy_enabled,
            );

            draw_button(
                rt,
                &self.dwrite,
                &self.btn_fmt,
                &CLASH_BTN_RECT,
                "Clash",
                snap.clash_running,
                true,
                hover == Some(Hit::ClashSwitch),
            );

            // 第三行：状态文字
            draw_text(
                &self.dwrite,
                rt,
                &snap.status,
                &self.status_fmt,
                &STATUS_TEXT_RECT,
                col(110, 119, 129),
            );

            rt.EndDraw(None, None)
        }
    }
}

fn col(r: u8, g: u8, b: u8) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: 1.0,
    }
}

fn make_format(
    dwrite: &IDWriteFactory,
    size: f32,
    weight: DWRITE_FONT_WEIGHT,
    align: DWRITE_TEXT_ALIGNMENT,
) -> windows::core::Result<IDWriteTextFormat> {
    // 「微软雅黑」覆盖中文；缺字时 DirectWrite 自动回退到系统字体（含 emoji）。
    let families = [w!("Microsoft YaHei UI"), w!("Microsoft YaHei"), w!("Segoe UI"), w!("Arial")];
    let mut last_err = None;
    for family in families {
        let result = unsafe {
            dwrite.CreateTextFormat(
                family,
                None::<&IDWriteFontCollection>,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("zh-CN"),
            )
        };
        match result {
            Ok(format) => {
                unsafe {
                    let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                    let _ = format.SetTextAlignment(align);
                    let _ = format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                }
                return Ok(format);
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL)))
}

fn fill_round(rt: &ID2D1HwndRenderTarget, rect: &RectF, radius: f32, color: D2D1_COLOR_F) {
    unsafe {
        let rounded = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            },
            radiusX: radius,
            radiusY: radius,
        };
        if let Ok(brush) = rt.CreateSolidColorBrush(&color, None) {
            rt.FillRoundedRectangle(&rounded, &brush);
        }
    }
}

fn draw_button(
    rt: &ID2D1HwndRenderTarget,
    dwrite: &IDWriteFactory,
    format: &IDWriteTextFormat,
    rect: &RectF,
    label: &str,
    on: bool,
    enabled: bool,
    hovered: bool,
) {
    let (bg, fg) = if !enabled {
        (col(244, 245, 247), col(182, 189, 198))
    } else if on {
        (col(31, 35, 40), col(255, 255, 255))
    } else if hovered {
        (col(227, 232, 238), col(75, 85, 99))
    } else {
        (col(238, 241, 244), col(75, 85, 99))
    };
    fill_round(rt, rect, rect.height() / 2.0, bg);
    draw_text(dwrite, rt, label, format, rect, fg);
}

fn draw_text(
    dwrite: &IDWriteFactory,
    rt: &ID2D1HwndRenderTarget,
    text: &str,
    format: &IDWriteTextFormat,
    rect: &RectF,
    color: D2D1_COLOR_F,
) {
    let fitted = fit_text(dwrite, format, text, rect.width());
    if fitted.is_empty() {
        return;
    }
    unsafe {
        let Ok(layout) = dwrite.CreateTextLayout(&fitted, format, rect.width(), rect.height()) else {
            return;
        };
        let Ok(brush) = rt.CreateSolidColorBrush(&color, None) else {
            return;
        };
        rt.DrawTextLayout(
            Vector2 { X: rect.left, Y: rect.top },
            &layout,
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
        );
    }
}

fn measure_width(dwrite: &IDWriteFactory, format: &IDWriteTextFormat, units: &[u16]) -> f32 {
    unsafe {
        match dwrite.CreateTextLayout(units, format, 100_000.0, 1000.0) {
            Ok(layout) => {
                let mut metrics = DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut metrics).is_ok() {
                    metrics.widthIncludingTrailingWhitespace.max(metrics.width)
                } else {
                    0.0
                }
            }
            Err(_) => 0.0,
        }
    }
}

/// 单行文字超出 `max_width` 时按字符截断并追加省略号「…」（不拆代理对）。
fn fit_text(
    dwrite: &IDWriteFactory,
    format: &IDWriteTextFormat,
    text: &str,
    max_width: f32,
) -> Vec<u16> {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.is_empty() {
        return units;
    }
    if measure_width(dwrite, format, &units) <= max_width {
        return units;
    }

    let ellipsis: Vec<u16> = "…".encode_utf16().collect();
    let mut bounds: Vec<usize> = Vec::with_capacity(text.chars().count() + 1);
    bounds.push(0);
    for ch in text.chars() {
        let last = *bounds.last().unwrap_or(&0);
        bounds.push(last + ch.len_utf16());
    }

    let mut lo = 0usize;
    let mut hi = bounds.len() - 1;
    let mut best = 0usize;
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let mut candidate = units[..bounds[mid]].to_vec();
        candidate.extend_from_slice(&ellipsis);
        if measure_width(dwrite, format, &candidate) <= max_width {
            best = mid;
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }

    let mut out = units[..bounds[best]].to_vec();
    out.extend_from_slice(&ellipsis);
    out
}

// ---------------------------------------------------------------------------
// 窗口上下文与消息处理
// ---------------------------------------------------------------------------

struct WindowCtx {
    shared: Arc<AppShared>,
    renderer: Option<Renderer>,
    dpi: u32,
    hovering: Option<Hit>,
    tracking_leave: bool,
    pressed: Option<Hit>,
    drag_offset: Option<(i32, i32)>,
    /// 缓存的三态托盘图标（Drop 时 DestroyIcon）。
    tray_icons: tray::TrayIcons,
    /// 已显示到托盘的三态与 tooltip，用于去重避免无意义的 Shell_NotifyIconW 调用。
    tray_state: Option<tray::TrayState>,
    tray_tip: String,
    activate_msg: u32,
    arrow_cursor: HCURSOR,
    hand_cursor: HCURSOR,
}

impl WindowCtx {
    fn pixel_to_dip(&self, x: i32, y: i32) -> (f32, f32) {
        let scale = 96.0 / self.dpi.max(1) as f32;
        (x as f32 * scale, y as f32 * scale)
    }
}

unsafe fn show_and_activate(hwnd: HWND) {
    if IsIconic(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    } else {
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
    }
    let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOPMOST),
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
    );
    let _ = SetForegroundWindow(hwnd);
    let _ = InvalidateRect(Some(hwnd), None, false);
}

unsafe fn toggle_visibility(hwnd: HWND) {
    let visible = IsWindowVisible(hwnd).as_bool();
    if visible && !IsIconic(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_HIDE);
    } else {
        show_and_activate(hwnd);
    }
}

/// 读当前快照，按三态切换托盘图标与 tooltip（状态/文字未变时跳过）。
/// `initial = true` 走 `NIM_ADD`（启动初始化），否则走 `NIM_MODIFY`。
unsafe fn sync_tray(ctx: &mut WindowCtx, hwnd: HWND, initial: bool) {
    let snap = ctx.shared.snapshot();
    let state = tray::tray_state_for(&snap);
    let tip = tray::tooltip_for(&snap);
    if !initial && ctx.tray_state == Some(state) && ctx.tray_tip == tip {
        return;
    }
    let icon = ctx.tray_icons.for_state(state);
    let ok = if initial {
        tray::add_tray(hwnd, icon, WM_APP_TRAY, &tip)
    } else {
        tray::update_tray(hwnd, icon, &tip, WM_APP_TRAY)
    };
    if ok {
        ctx.tray_state = Some(state);
        ctx.tray_tip = tip;
    } else {
        log::warn(if initial {
            "添加托盘图标失败"
        } else {
            "更新托盘图标失败"
        });
    }
}

unsafe fn save_state(ctx: &WindowCtx, hwnd: HWND) {
    // 最小化时 GetWindowRect 返回 -32000 占位坐标，不能把占位值写进配置
    if !IsIconic(hwnd).as_bool() {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            ctx.shared.set_window_pos(WindowPos {
                x: rect.left,
                y: rect.top,
            });
        }
    }
    ctx.shared.set_auto_switch(ctx.shared.snapshot().auto_switch);
    if let Err(err) = ctx.shared.save_config() {
        log::warn(&format!("保存配置失败: {err}"));
    }
}

unsafe fn request_exit(ctx: &WindowCtx, hwnd: HWND) {
    save_state(ctx, hwnd);
    log::info("收到退出命令：已保存配置，销毁窗口");
    let _ = DestroyWindow(hwnd);
}

unsafe fn show_tray_menu(ctx: &mut WindowCtx, hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(menu, MF_STRING, MENU_ID_SHOW as usize, w!("显示挂件"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, MENU_ID_EXIT as usize, w!("退出"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        None,
        hwnd,
        None,
    );
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);

    match cmd.0 as u32 {
        MENU_ID_SHOW => show_and_activate(hwnd),
        MENU_ID_EXIT => request_exit(ctx, hwnd),
        _ => {}
    }
}

unsafe fn handle_click(ctx: &mut WindowCtx, hwnd: HWND, hit: Hit) {
    match hit {
        Hit::None => {}
        Hit::Close => {
            // 只隐藏到托盘，不退出进程
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        Hit::Minimize => {
            // 最小化到任务栏（任务栏按钮可点开还原）
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        Hit::AutoSwitch => {
            let snap = ctx.shared.snapshot();
            if !snap.auto_switch_enabled() {
                return;
            }
            // 不做乐观翻转：只通知工作线程按真实配置取反、持久化并回写快照/状态
            ctx.shared.send_command(Command::ToggleAutoSwitch(!snap.auto_switch));
        }
        Hit::ProxySwitch => {
            let snap = ctx.shared.snapshot();
            if !snap.system_proxy_enabled() {
                return;
            }
            // 不做乐观翻转：只通知工作线程写注册表，真实结果由 worker 回写快照
            // （写失败时状态行显示错误提示，开关保持注册表真实值）。
            ctx.shared.send_command(Command::ToggleSystemProxy(!snap.system_proxy));
        }
        Hit::ClashSwitch => {
            let snap = ctx.shared.snapshot();
            // 不做乐观翻转：只通知工作线程按真实运行态启停，真实结果由 worker 回写快照
            // （启动可能等待控制端口，期间状态行由 worker 写入「正在启动…」/「监控中」等）。
            ctx.shared.send_command(Command::ToggleClash(!snap.clash_running));
        }
    }
}

unsafe fn update_hover(ctx: &mut WindowCtx, hwnd: HWND, px: i32, py: i32) {
    let (dx, dy) = ctx.pixel_to_dip(px, py);
    let hit = hit_test(dx, dy);
    let snap = ctx.shared.snapshot();
    let hover = if hit_enabled(hit, &snap) { Some(hit) } else { None };
    if hover != ctx.hovering {
        ctx.hovering = hover;
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    if !ctx.tracking_leave {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        if TrackMouseEvent(&mut tme).is_ok() {
            ctx.tracking_leave = true;
        }
    }
}

extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                let ctx_ptr = (*cs).lpCreateParams as isize;
                if ctx_ptr != 0 {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr);
                }
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ctx_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowCtx;
        if ctx_ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ctx = &mut *ctx_ptr;

        match msg {
            WM_ERASEBKGND => return LRESULT(1),

            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _hdc = BeginPaint(hwnd, &mut ps);
                let snap = ctx.shared.snapshot();
                let hovering = ctx.hovering;
                let hover = hovering.filter(|h| hit_enabled(*h, &snap));
                if let Some(renderer) = ctx.renderer.as_mut() {
                    renderer.render(hwnd, &snap, hover);
                }
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }

            WM_SIZE => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }

            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xFFFF) as u32;
                if new_dpi >= 48 {
                    ctx.dpi = new_dpi;
                    if let Some(renderer) = ctx.renderer.as_mut() {
                        renderer.set_dpi(new_dpi);
                    }
                }
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    let r = *suggested;
                    let w = r.right - r.left;
                    let h = r.bottom - r.top;
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    apply_round_corners(hwnd, w, h, ctx.dpi);
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }

            WM_MOUSEMOVE => {
                if let Some((ox, oy)) = ctx.drag_offset {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_ok() {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            pt.x - ox,
                            pt.y - oy,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    return LRESULT(0);
                }
                let (px, py) = lparam_xy(lparam);
                update_hover(ctx, hwnd, px, py);
                return LRESULT(0);
            }

            WM_MOUSELEAVE => {
                ctx.tracking_leave = false;
                if ctx.hovering.is_some() {
                    ctx.hovering = None;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }

            WM_LBUTTONDOWN => {
                let (px, py) = lparam_xy(lparam);
                let (dx, dy) = ctx.pixel_to_dip(px, py);
                let hit = hit_test(dx, dy);
                match hit {
                    Hit::None => {
                        // 空白处：开始拖动
                        let mut pt = POINT::default();
                        let mut rect = RECT::default();
                        if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut rect).is_ok() {
                            ctx.drag_offset = Some((pt.x - rect.left, pt.y - rect.top));
                            SetCapture(hwnd);
                        }
                    }
                    other => {
                        let snap = ctx.shared.snapshot();
                        if hit_enabled(other, &snap) {
                            ctx.pressed = Some(other);
                            SetCapture(hwnd);
                        }
                    }
                }
                return LRESULT(0);
            }

            WM_LBUTTONUP => {
                if ctx.drag_offset.is_some() {
                    ctx.drag_offset = None;
                    let _ = ReleaseCapture();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    save_state(ctx, hwnd);
                    return LRESULT(0);
                }
                if let Some(pressed) = ctx.pressed.take() {
                    let _ = ReleaseCapture();
                    let (px, py) = lparam_xy(lparam);
                    let (dx, dy) = ctx.pixel_to_dip(px, py);
                    if hit_test(dx, dy) == pressed {
                        let snap = ctx.shared.snapshot();
                        if hit_enabled(pressed, &snap) {
                            handle_click(ctx, hwnd, pressed);
                        }
                    }
                    return LRESULT(0);
                }
                return LRESULT(0);
            }

            WM_SETCURSOR => {
                let hit_test_id = (lparam.0 & 0xFFFF) as u32;
                if hit_test_id == HTCLIENT {
                    let mut pt = POINT::default();
                    let cursor = if GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool() {
                        let (dx, dy) = ctx.pixel_to_dip(pt.x, pt.y);
                        let hit = hit_test(dx, dy);
                        let snap = ctx.shared.snapshot();
                        if hit_enabled(hit, &snap) {
                            ctx.hand_cursor
                        } else {
                            ctx.arrow_cursor
                        }
                    } else {
                        ctx.arrow_cursor
                    };
                    SetCursor(Some(cursor));
                    return LRESULT(1);
                }
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            WM_CLOSE => {
                // Alt+F4 / 系统关闭 = 隐藏到托盘
                let _ = ShowWindow(hwnd, SW_HIDE);
                return LRESULT(0);
            }

            WM_QUERYENDSESSION => {
                save_state(ctx, hwnd);
                return LRESULT(1);
            }

            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    save_state(ctx, hwnd);
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }

            WM_DESTROY => {
                tray::remove_tray(hwnd);
                PostQuitMessage(0);
                return LRESULT(0);
            }

            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            WM_APP_UPDATE => {
                // 快照更新：同步托盘三态图标与 tooltip，再重绘窗口
                sync_tray(ctx, hwnd, false);
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }

            WM_APP_TRAY => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                match mouse_msg {
                    WM_LBUTTONUP => toggle_visibility(hwnd),
                    WM_RBUTTONUP => show_tray_menu(ctx, hwnd),
                    _ => {}
                }
                return LRESULT(0);
            }

            _ => {
                if ctx.activate_msg != 0 && msg == ctx.activate_msg {
                    show_and_activate(hwnd);
                    return LRESULT(0);
                }
            }
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

pub fn run(shared: Arc<AppShared>) -> windows::core::Result<()> {
    unsafe {
        // 进程 DPI 感知：PerMonitorV2（在创建任何窗口前设置）
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let hmodule = GetModuleHandleW(None)?;
        let hinst = HINSTANCE(hmodule.0);
        let arrow = LoadCursorW(None, IDC_ARROW).unwrap_or(HCURSOR(ptr::null_mut()));
        let hand = LoadCursorW(None, IDC_HAND).unwrap_or(arrow);

        let class_name = w!("ClashHudMainWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: HICON(ptr::null_mut()),
            hCursor: arrow,
            hbrBackground: HBRUSH(ptr::null_mut()),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
            hIconSm: HICON(ptr::null_mut()),
        };
        if RegisterClassExW(&wc) == 0 {
            let err = windows::core::Error::from_thread();
            log::error(&format!("RegisterClassExW 失败: {err}"));
            return Err(err);
        }

        let dpi_sys = GetDpiForSystem().max(96);
        let w0 = scale_dip(LOGICAL_W, dpi_sys);
        let h0 = scale_dip(LOGICAL_H, dpi_sys);
        let saved_pos = shared
            .config
            .lock()
            .map(|c| c.window_pos)
            .unwrap_or_default();
        let pos = sanitize_pos(saved_pos, w0, h0, dpi_sys);

        let activate_name = windows::core::HSTRING::from(ACTIVATE_MESSAGE_NAME);
        let activate_msg = RegisterWindowMessageW(&activate_name);

        let renderer = match Renderer::new(dpi_sys) {
            Ok(r) => Some(r),
            Err(err) => {
                log::warn(&format!("Direct2D/DirectWrite 初始化失败: {err}"));
                None
            }
        };

        let ctx = Box::new(WindowCtx {
            shared: shared.clone(),
            renderer,
            dpi: dpi_sys,
            hovering: None,
            tracking_leave: false,
            pressed: None,
            drag_offset: None,
            tray_icons: tray::TrayIcons::create(),
            tray_state: None,
            tray_tip: String::new(),
            activate_msg,
            arrow_cursor: arrow,
            hand_cursor: hand,
        });
        let ctx_ptr = Box::into_raw(ctx);

        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_APPWINDOW,
            class_name,
            w!("clash-hud"),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU,
            pos.x,
            pos.y,
            w0,
            h0,
            None,
            None,
            Some(hinst),
            Some(ctx_ptr as *const c_void),
        ) {
            Ok(hwnd) => hwnd,
            Err(err) => {
                drop(Box::from_raw(ctx_ptr));
                log::error(&format!("CreateWindowExW 失败: {err}"));
                return Err(err);
            }
        };

        // 按窗口实际所在显示器的 DPI 调整尺寸与圆角区域
        let real_dpi = GetDpiForWindow(hwnd).max(96);
        let w = scale_dip(LOGICAL_W, real_dpi);
        let h = scale_dip(LOGICAL_H, real_dpi);
        if real_dpi != dpi_sys {
            let _ = SetWindowPos(hwnd, None, pos.x, pos.y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            let ctx = &mut *ctx_ptr;
            ctx.dpi = real_dpi;
            if let Some(renderer) = ctx.renderer.as_mut() {
                renderer.set_dpi(real_dpi);
            }
        }
        apply_round_corners(hwnd, w, h, real_dpi);
        // 任务栏 / Alt-Tab 图标：复用托盘图标（绿色对勾）
        let win_icon = (*ctx_ptr).tray_icons.for_state(tray::TrayState::Ok);
        let _ = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(win_icon.0 as isize)),
        );
        let _ = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(win_icon.0 as isize)),
        );

        // 托盘图标：按启动时快照选择三态图标与 tooltip
        sync_tray(&mut *ctx_ptr, hwnd, true);

        shared.set_hwnd(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = InvalidateRect(Some(hwnd), None, false);

        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        shared.clear_hwnd();
        if IsWindow(Some(hwnd)).as_bool() {
            tray::remove_tray(hwnd);
        }

        // 回收上下文（WM_NCDESTROY 不再释放，避免消息处理过程中出现悬垂借用）；
        // TrayIcons 的 Drop 负责 DestroyIcon。
        let ctx = Box::from_raw(ctx_ptr);
        drop(ctx);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_test_layout_regions() {
        // 关闭 ×
        assert_eq!(hit_test(236.0, 18.0), Hit::Close);
        // 最小化 —
        assert_eq!(hit_test(210.0, 18.0), Hit::Minimize);
        // 三个开关
        assert_eq!(hit_test(50.0, 50.0), Hit::AutoSwitch);
        assert_eq!(hit_test(140.0, 50.0), Hit::ProxySwitch);
        assert_eq!(hit_test(220.0, 50.0), Hit::ClashSwitch);
        // 第一行节点名区域是空白拖动区
        assert_eq!(hit_test(60.0, 20.0), Hit::None);
        // 状态行是空白拖动区
        assert_eq!(hit_test(100.0, 76.0), Hit::None);
        // 边缘空白
        assert_eq!(hit_test(4.0, 4.0), Hit::None);
    }

    #[test]
    fn buttons_fit_inside_logical_window() {
        assert!(AUTO_BTN_RECT.left >= 0.0);
        assert!(CLASH_BTN_RECT.right <= LOGICAL_W);
        assert!(STATUS_TEXT_RECT.bottom <= LOGICAL_H);
        assert!(CLOSE_RECT.right <= LOGICAL_W);
        assert!(MIN_RECT.right <= LOGICAL_W);
        assert!(MIN_RECT.right < CLOSE_RECT.left);
        assert!(DELAY_TEXT_RECT.right <= MIN_RECT.left);
        assert!(NODE_TEXT_RECT.right < DELAY_TEXT_RECT.left);
        // 开关互不重叠
        assert!(AUTO_BTN_RECT.right < PROXY_BTN_RECT.left);
        assert!(PROXY_BTN_RECT.right < CLASH_BTN_RECT.left);
    }

    #[test]
    fn scale_dip_scales_with_dpi() {
        assert_eq!(scale_dip(260.0, 96), 260);
        assert_eq!(scale_dip(260.0, 192), 520);
        assert_eq!(scale_dip(96.0, 144), 144);
        assert_eq!(scale_dip(24.0, 144), 36);
    }

    #[test]
    fn hit_enabled_respects_clash_running() {
        let mut snap = Snapshot::default();
        assert!(hit_enabled(Hit::AutoSwitch, &snap));
        assert!(hit_enabled(Hit::ProxySwitch, &snap));
        assert!(hit_enabled(Hit::ClashSwitch, &snap));
        assert!(hit_enabled(Hit::Close, &snap));
        assert!(hit_enabled(Hit::Minimize, &snap));
        assert!(!hit_enabled(Hit::None, &snap));

        snap.clash_running = false;
        assert!(!hit_enabled(Hit::AutoSwitch, &snap));
        assert!(!hit_enabled(Hit::ProxySwitch, &snap));
        assert!(hit_enabled(Hit::ClashSwitch, &snap));
        assert!(hit_enabled(Hit::Close, &snap));
        assert!(hit_enabled(Hit::Minimize, &snap));
    }
}
