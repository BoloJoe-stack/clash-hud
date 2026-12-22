//! 托盘图标：Shell_NotifyIconW + 程序化生成的三态图标。
//!
//! 三态由纯函数 [`tray_state_for`] 从快照判定（便于单测）：
//! - 监控中 / 已暂停：[`TrayState::Ok`] —— 绿色圆形 + 白色对勾；
//! - 异常 / 刚切换：[`TrayState::Warn`] —— 橙色三角 + 白色感叹号；
//! - 未连接 / 未运行：[`TrayState::Off`] —— 灰色圆环。
//!
//! tooltip 由 [`tooltip_for`] 生成（状态文字 + 已连接时的当前节点名），
//! 按 `NOTIFYICONDATAW.szTip` 的 UTF-16 上限截断且不拆分代理对。

use crate::app::Snapshot;
use crate::monitor;
use crate::worker;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    HBITMAP, HGDIOBJ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HICON, ICONINFO};
use windows::core::BOOL;

pub const TRAY_ICON_ID: u32 = 1;

/// 监控中 / 正常状态的圆点颜色。
pub const COLOR_OK: (u8, u8, u8) = (0x2D, 0xA4, 0x4E);
/// 异常或刚切换。
pub const COLOR_WARN: (u8, u8, u8) = (0xD9, 0x77, 0x06);
/// 未连接 / 未运行。
pub const COLOR_OFF: (u8, u8, u8) = (0x8C, 0x95, 0x9F);

/// 托盘图标三态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// 监控中 / 已暂停（Clash 运行且控制端口可达，无异常/切换提示）。
    Ok,
    /// 异常或刚发生切换（切换中、已切到 X、切换失败、候选池全挂、开关错误）。
    Warn,
    /// 未连接 / Clash 未运行（控制端口不可达或主程序未运行）。
    Off,
}

/// 按 SPEC/回传口径把快照收敛为托盘三态：
/// - `!clash_running` 或 `!port_reachable` → [`TrayState::Off`]（最高优先级）；
/// - `switching` 或状态为「已切到 …」「切换失败：…」「候选池全部不可用」或开关错误文案 → [`TrayState::Warn`]；
/// - 其余（监控中 / 已暂停）→ [`TrayState::Ok`]（「已暂停」按 05 回传建议沿用正常色）。
pub fn tray_state_for(snap: &Snapshot) -> TrayState {
    if !snap.clash_running || !snap.port_reachable {
        return TrayState::Off;
    }
    if snap.switching
        || snap.status.starts_with(monitor::STATUS_SWITCHED_PREFIX)
        || snap.status.starts_with(monitor::STATUS_SWITCH_FAILED_PREFIX)
        || snap.status == monitor::STATUS_POOL_UNAVAILABLE
        || snap.status.starts_with(worker::STATUS_PROXY_ERROR_PREFIX)
        || snap.status.starts_with(worker::STATUS_CLASH_START_ERROR_PREFIX)
        || snap.status.starts_with(worker::STATUS_CLASH_STOP_ERROR_PREFIX)
    {
        TrayState::Warn
    } else {
        TrayState::Ok
    }
}

/// `NOTIFYICONDATAW.szTip` 的 UTF-16 容量（含结尾 NUL 终止符）。
pub const TIP_CAPACITY: usize = 128;
/// tooltip 最多占用的 UTF-16 码元数（留 1 个给 NUL）。
pub const MAX_TIP_UNITS: usize = TIP_CAPACITY - 1;

/// tooltip 文字：`clash-hud · <状态>`，已连接且有具体节点时追加 ` · <节点名>`；
/// 未运行/未连接只显示状态。超过 [`MAX_TIP_UNITS`] 时截断并以「…」结尾（不拆代理对）。
pub fn tooltip_for(snap: &Snapshot) -> String {
    let status = snap.status.trim();
    let mut tip = if status.is_empty() {
        "clash-hud".to_string()
    } else {
        format!("clash-hud · {status}")
    };
    if snap.clash_running && snap.port_reachable {
        let node = snap.node_name.trim();
        if !node.is_empty() && node != "--" {
            tip.push_str(" · ");
            tip.push_str(node);
        }
    }
    String::from_utf16(&truncate_tip_units(&tip, MAX_TIP_UNITS)).unwrap_or(tip)
}

/// 把文字编码为 UTF-16 并截断到 `max_units` 个码元：超长时保留前缀 + 「…」，
/// 且绝不留下半个代理对（高代理项后必须有对应低代理项）。
pub fn truncate_tip_units(text: &str, max_units: usize) -> Vec<u16> {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max_units {
        return units;
    }
    if max_units == 0 {
        return Vec::new();
    }
    // 预留 1 个码元放省略号 U+2026（非代理项）。
    let mut end = max_units - 1;
    if end < units.len() && (0xDC00..=0xDFFF).contains(&units[end]) {
        // 切点落在代理对的后半：回退 1，丢掉前半高代理项。
        end = end.saturating_sub(1);
    }
    let mut out = units[..end].to_vec();
    out.push(0x2026);
    out
}

fn rgb_f(rgb: (u8, u8, u8)) -> [f32; 3] {
    [rgb.0 as f32 / 255.0, rgb.1 as f32 / 255.0, rgb.2 as f32 / 255.0]
}

/// 用 32×32 像素着色函数生成带 alpha 的 HICON；`pixel` 返回直通 (r,g,b,a)，坐标取像素中心。
fn create_icon_from_pixels<F>(pixel: F) -> Option<HICON>
where
    F: Fn(f32, f32) -> (f32, f32, f32, f32),
{
    const SIZE: i32 = 32;
    unsafe {
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let color_bmp: HBITMAP = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return None;
        }

        let pixels = bits as *mut u8;
        for y in 0..SIZE {
            for x in 0..SIZE {
                let (r, g, b, a) = pixel(x as f32 + 0.5, y as f32 + 0.5);
                let a = a.clamp(0.0, 1.0);
                let idx = ((y * SIZE + x) * 4) as usize;
                // 32bpp 预乘 BGRA
                *pixels.add(idx) = (b.clamp(0.0, 1.0) * a * 255.0) as u8;
                *pixels.add(idx + 1) = (g.clamp(0.0, 1.0) * a * 255.0) as u8;
                *pixels.add(idx + 2) = (r.clamp(0.0, 1.0) * a * 255.0) as u8;
                *pixels.add(idx + 3) = (a * 255.0) as u8;
            }
        }

        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, None);
        let info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        icon
    }
}

/// 有符号距离转覆盖率（`d < 0` 在形状内部）。
fn coverage(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

/// 点到线段的最短距离。
fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (vx, vy) = (bx - ax, by - ay);
    let (wx, wy) = (px - ax, py - ay);
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 0.0 {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (cx, cy) = (ax + t * vx, ay + t * vy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// 闪电多边形顶点（32×32 画布坐标）。
const BOLT: [(f32, f32); 6] = [
    (19.0, 2.5),
    (6.5, 17.5),
    (14.5, 17.5),
    (11.0, 29.5),
    (25.5, 12.5),
    (17.5, 12.5),
];

/// 奇偶射线法判断点是否在多边形内。
fn point_in_polygon(px: f32, py: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = poly.len();
    for i in 0..n {
        let (x1, y1) = poly[i];
        let (x2, y2) = poly[(i + 1) % n];
        if (y1 > py) != (y2 > py) {
            let xin = x1 + (py - y1) * (x2 - x1) / (y2 - y1);
            if px < xin {
                inside = !inside;
            }
        }
    }
    inside
}

/// 多边形近似有符号距离：内部为负。
fn sd_polygon(px: f32, py: f32, poly: &[(f32, f32)]) -> f32 {
    let n = poly.len();
    let mut d = f32::INFINITY;
    for i in 0..n {
        let (ax, ay) = poly[i];
        let (bx, by) = poly[(i + 1) % n];
        d = d.min(seg_dist(px, py, ax, ay, bx, by));
    }
    if point_in_polygon(px, py, poly) {
        -d
    } else {
        d
    }
}

/// 在基础色上叠加白色符号（`sym` 为符号覆盖率，`shape` 为形状覆盖率），返回直通 RGBA。
fn compose(base: [f32; 3], shape: f32, sym: f32) -> (f32, f32, f32, f32) {
    let s = (sym * shape).clamp(0.0, 1.0);
    let r = base[0] + (1.0 - base[0]) * s;
    let g = base[1] + (1.0 - base[1]) * s;
    let b = base[2] + (1.0 - base[2]) * s;
    (r, g, b, shape)
}

/// 三态图标单像素着色（直通 RGBA；坐标为像素中心），与 GDI 解耦便于单测。
/// 三态都是闪电：Ok=绿色实心闪电，Warn=橙色闪电 + 白色感叹号，Off=灰色空心闪电。
pub fn state_pixel(state: TrayState, x: f32, y: f32) -> (f32, f32, f32, f32) {
    let d = sd_polygon(x, y, &BOLT);
    match state {
        TrayState::Ok => {
            let base = rgb_f(COLOR_OK);
            let shape = coverage(d);
            compose(base, shape, 0.0)
        }
        TrayState::Warn => {
            let base = rgb_f(COLOR_WARN);
            let shape = coverage(d);
            // 感叹号：竖条 + 圆点
            let bar = seg_dist(x, y, 17.0, 10.5, 17.0, 15.5) - 1.25;
            let dot = ((x - 17.0).powi(2) + (y - 19.5).powi(2)).sqrt() - 1.35;
            let sym = coverage(bar.min(dot));
            compose(base, shape, sym)
        }
        TrayState::Off => {
            let base = rgb_f(COLOR_OFF);
            // 空心闪电：沿轮廓的描边（|d| < 1.4）
            let shape = coverage(d.abs() - 1.4);
            compose(base, shape, 0.0)
        }
    }
}

/// 生成三态图标：Ok=绿色实心闪电，Warn=橙色闪电 + 白色感叹号，Off=灰色空心闪电。
pub fn create_state_icon(state: TrayState) -> Option<HICON> {
    create_icon_from_pixels(move |x, y| state_pixel(state, x, y))
}

/// 生成 32×32 的实心圆点 HICON（带抗锯齿与 alpha 通道；T1 接口保留）。
pub fn create_dot_icon(rgb: (u8, u8, u8)) -> Option<HICON> {
    let base = rgb_f(rgb);
    create_icon_from_pixels(move |x, y| {
        let dist = ((x - 15.5).powi(2) + (y - 15.5).powi(2)).sqrt();
        let alpha = (12.0 - dist + 0.5).clamp(0.0, 1.0);
        (base[0], base[1], base[2], alpha)
    })
}

/// 缓存的三枚托盘 HICON（进程生命周期内只创建一次，Drop 时 `DestroyIcon`）。
pub struct TrayIcons {
    ok: HICON,
    warn: HICON,
    off: HICON,
}

impl TrayIcons {
    pub fn create() -> Self {
        let make = |state: TrayState, color: (u8, u8, u8)| {
            create_state_icon(state)
                .or_else(|| create_dot_icon(color))
                .unwrap_or(HICON(std::ptr::null_mut()))
        };
        Self {
            ok: make(TrayState::Ok, COLOR_OK),
            warn: make(TrayState::Warn, COLOR_WARN),
            off: make(TrayState::Off, COLOR_OFF),
        }
    }

    pub fn for_state(&self, state: TrayState) -> HICON {
        match state {
            TrayState::Ok => self.ok,
            TrayState::Warn => self.warn,
            TrayState::Off => self.off,
        }
    }
}

impl Drop for TrayIcons {
    fn drop(&mut self) {
        for icon in [self.ok, self.warn, self.off] {
            if !icon.0.is_null() {
                unsafe {
                    let _ = DestroyIcon(icon);
                }
            }
        }
    }
}

fn build_nid(hwnd: HWND, icon: HICON, tip: &str, callback_msg: u32) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = callback_msg;
    nid.hIcon = icon;
    // 按 UTF-16 上限截断且不拆代理对（szTip 需留 NUL 终止符）
    let wide = truncate_tip_units(tip, nid.szTip.len() - 1);
    nid.szTip[..wide.len()].copy_from_slice(&wide);
    nid
}

/// 添加托盘图标；`callback_msg` 为托盘鼠标事件回调窗口消息。
pub fn add_tray(hwnd: HWND, icon: HICON, callback_msg: u32, tip: &str) -> bool {
    let nid = build_nid(hwnd, icon, tip, callback_msg);
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() }
}

/// 更新托盘图标与悬浮提示（按三态切换图标与 tooltip）。
pub fn update_tray(hwnd: HWND, icon: HICON, tip: &str, callback_msg: u32) -> bool {
    let nid = build_nid(hwnd, icon, tip, callback_msg);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() }
}

pub fn remove_tray(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap_ok(status: &str) -> Snapshot {
        Snapshot {
            node_name: "🇭🇰|香港-中转 02".to_string(),
            delay_ms: Some(72),
            auto_switch: true,
            system_proxy: true,
            clash_running: true,
            status: status.to_string(),
            port_reachable: true,
            switching: false,
        }
    }

    #[test]
    fn state_off_when_clash_not_running_or_port_unreachable() {
        let mut snap = snap_ok(monitor::STATUS_MONITORING);
        snap.clash_running = false;
        // 未运行优先级最高：即使端口标志/状态看起来正常也判 Off
        assert_eq!(tray_state_for(&snap), TrayState::Off);

        let mut snap = snap_ok(monitor::STATUS_OPEN_CONTROLLER);
        snap.port_reachable = false;
        assert_eq!(tray_state_for(&snap), TrayState::Off);

        // Off 压过 Warn 条件
        let mut snap = snap_ok(monitor::STATUS_POOL_UNAVAILABLE);
        snap.port_reachable = false;
        assert_eq!(tray_state_for(&snap), TrayState::Off);
        snap.port_reachable = true;
        snap.clash_running = false;
        assert_eq!(tray_state_for(&snap), TrayState::Off);
    }

    #[test]
    fn state_warn_for_switching_and_abnormal_statuses() {
        let mut snap = snap_ok(monitor::STATUS_MONITORING);
        snap.switching = true;
        assert_eq!(tray_state_for(&snap), TrayState::Warn);

        let warn_statuses = [
            "已切到 🇯🇵 日本 01".to_string(),
            format!("{}{}", monitor::STATUS_SWITCH_FAILED_PREFIX, "PUT 500"),
            monitor::STATUS_POOL_UNAVAILABLE.to_string(),
            format!("{}{}", worker::STATUS_PROXY_ERROR_PREFIX, "拒绝访问"),
            format!("{}{}", worker::STATUS_CLASH_START_ERROR_PREFIX, "找不到可执行文件"),
            format!("{}{}", worker::STATUS_CLASH_STOP_ERROR_PREFIX, "OpenProcess 失败"),
        ];
        for status in warn_statuses {
            let snap = snap_ok(&status);
            assert_eq!(tray_state_for(&snap), TrayState::Warn, "status={status}");
        }
    }

    #[test]
    fn state_ok_for_monitoring_and_paused() {
        assert_eq!(
            tray_state_for(&snap_ok(monitor::STATUS_MONITORING)),
            TrayState::Ok
        );
        let mut paused = snap_ok(monitor::STATUS_PAUSED);
        paused.auto_switch = false;
        // 「已暂停」按 05 回传建议保持正常色
        assert_eq!(tray_state_for(&paused), TrayState::Ok);
    }

    #[test]
    fn tooltip_contains_status_and_node_when_connected() {
        let snap = snap_ok(monitor::STATUS_MONITORING);
        assert_eq!(tooltip_for(&snap), "clash-hud · 监控中 · 🇭🇰|香港-中转 02");

        let mut warn = snap.clone();
        warn.status = "已切到 🇯🇵 日本 01".to_string();
        warn.node_name = "🇯🇵 日本 01".to_string();
        assert_eq!(tooltip_for(&warn), "clash-hud · 已切到 🇯🇵 日本 01 · 🇯🇵 日本 01");

        let mut paused = snap.clone();
        paused.status = monitor::STATUS_PAUSED.to_string();
        paused.auto_switch = false;
        assert_eq!(tooltip_for(&paused), "clash-hud · 已暂停 · 🇭🇰|香港-中转 02");
    }

    #[test]
    fn tooltip_omits_node_when_off_or_without_concrete_node() {
        let mut not_running = snap_ok(monitor::STATUS_CLASH_NOT_RUNNING);
        not_running.clash_running = false;
        not_running.port_reachable = false;
        not_running.node_name = "--".to_string();
        assert_eq!(tooltip_for(&not_running), "clash-hud · Clash 未运行");

        let mut open = snap_ok(monitor::STATUS_OPEN_CONTROLLER);
        open.port_reachable = false;
        open.node_name = "🇭🇰 香港 01".to_string();
        assert_eq!(
            tooltip_for(&open),
            format!("clash-hud · {}", monitor::STATUS_OPEN_CONTROLLER)
        );

        // 已连接但无具体节点（"--"/空）不追加节点
        let mut no_node = snap_ok(monitor::STATUS_MONITORING);
        no_node.node_name = "--".to_string();
        assert_eq!(tooltip_for(&no_node), "clash-hud · 监控中");
        no_node.node_name = "  ".to_string();
        assert_eq!(tooltip_for(&no_node), "clash-hud · 监控中");
    }

    #[test]
    fn state_icons_are_visually_distinct_shapes_and_colors() {
        // Ok：闪电内部纯绿，外形外（含包围盒内但闪电外的位置）透明
        let (r, g, b, a) = state_pixel(TrayState::Ok, 12.5, 12.5);
        assert!(a > 0.99);
        assert!(g > r + 0.3 && g > b + 0.3, "Ok 应为绿色系: {r},{g},{b}");
        assert_eq!(state_pixel(TrayState::Ok, 0.5, 0.5).3, 0.0);
        assert_eq!(state_pixel(TrayState::Ok, 10.0, 20.0).3, 0.0);

        // Warn：闪电内部非符号处纯橙；感叹号处接近白色；闪电外透明
        let (r, g, b, a) = state_pixel(TrayState::Warn, 12.5, 12.5);
        assert!(a > 0.99);
        assert!(r > g + 0.3 && g > b + 0.3, "Warn 应为橙色系: {r},{g},{b}");
        let (r, g, b, _) = state_pixel(TrayState::Warn, 17.0, 13.0);
        assert!(r > 0.9 && g > 0.9 && b > 0.9, "感叹号应为白色: {r},{g},{b}");
        assert_eq!(state_pixel(TrayState::Warn, 0.5, 0.5).3, 0.0);

        // Off：空心闪电（内部透明、轮廓上灰色）；与 Ok/Warn 的实心闪电形状不同
        let center = state_pixel(TrayState::Off, 16.0, 16.0);
        assert_eq!(center.3, 0.0, "Off 空心闪电内部应为空");
        let (r, g, b, a) = state_pixel(TrayState::Off, 14.5, 17.0);
        assert!(a > 0.99);
        assert!((r - g).abs() < 0.15 && (g - b).abs() < 0.15, "Off 应为灰色系: {r},{g},{b}");
        assert_eq!(state_pixel(TrayState::Off, 0.5, 0.5).3, 0.0);
    }

    #[test]
    fn state_icons_create_and_destroy_all_three() {
        let icons = TrayIcons::create();
        for state in [TrayState::Ok, TrayState::Warn, TrayState::Off] {
            let icon = icons.for_state(state);
            assert!(!icon.0.is_null(), "state={state:?}");
        }
        // Drop 时统一 DestroyIcon，不泄漏
    }

    #[test]
    fn tooltip_truncates_to_sz_tip_limit_without_splitting_surrogate() {
        let long_node = format!("{}{}", "港".repeat(140), "🇭🇰 超长节点");
        let snap = Snapshot {
            node_name: long_node,
            status: monitor::STATUS_MONITORING.to_string(),
            delay_ms: Some(72),
            ..Snapshot::default()
        };
        let tip = tooltip_for(&snap);
        let units = tip.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(units.len(), MAX_TIP_UNITS);
        assert_eq!(units.last().copied(), Some(0x2026));
        // 有效 UTF-16（不残留未配对代理项）
        assert!(String::from_utf16(&units).is_ok());
        assert!(tip.starts_with("clash-hud · 监控中 · 港"));

        // 代理对正好落在截断边界：高代理在 end-1、低代理在 end，须一起舍弃
        let text = format!("{}🇭🇰", "a".repeat(125));
        let out = truncate_tip_units(&text, 127);
        assert!(out.len() <= 127);
        assert_eq!(out.last().copied(), Some(0x2026));
        assert!(String::from_utf16(&out).is_ok());
        // 前缀 125 个 'a' + '…'，国旗被整体舍弃
        assert_eq!(out.len(), 126);

        // 不超限时原样返回
        let short = truncate_tip_units("clash-hud · 监控中", 127);
        assert_eq!(short, "clash-hud · 监控中".encode_utf16().collect::<Vec<u16>>());
        assert!(truncate_tip_units("abc", 0).is_empty());
    }
}
