//! 托盘图标：Shell_NotifyIconW + 程序化生成的状态圆点图标。
//!
//! 图标按颜色区分状态（T2–T5 用 `update_tray` 切换）：
//! - 监控中：绿色
//! - 异常 / 刚切换：橙色
//! - 未连接 / 未运行：灰色

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    HBITMAP, HGDIOBJ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};
use windows::core::BOOL;

pub const TRAY_ICON_ID: u32 = 1;

/// 监控中 / 正常状态的圆点颜色。
pub const COLOR_OK: (u8, u8, u8) = (0x2D, 0xA4, 0x4E);
/// 异常或刚切换。
#[allow(dead_code)]
pub const COLOR_WARN: (u8, u8, u8) = (0xD9, 0x77, 0x06);
/// 未连接 / 未运行。
#[allow(dead_code)]
pub const COLOR_OFF: (u8, u8, u8) = (0x8C, 0x95, 0x9F);

/// 生成 32×32 的实心圆点 HICON（带抗锯齿与 alpha 通道）。
pub fn create_dot_icon(rgb: (u8, u8, u8)) -> Option<HICON> {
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
        let (r, g, b) = rgb;
        let cx = 15.5f32;
        let cy = 15.5f32;
        let radius = 12.0f32;
        for y in 0..SIZE {
            for x in 0..SIZE {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let alpha = (radius - dist + 0.5).clamp(0.0, 1.0);
                let idx = ((y * SIZE + x) * 4) as usize;
                // 32bpp 预乘 BGRA
                *pixels.add(idx) = (b as f32 * alpha) as u8;
                *pixels.add(idx + 1) = (g as f32 * alpha) as u8;
                *pixels.add(idx + 2) = (r as f32 * alpha) as u8;
                *pixels.add(idx + 3) = (255.0 * alpha) as u8;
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

fn build_nid(hwnd: HWND, icon: HICON, tip: &str, callback_msg: u32) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = callback_msg;
    nid.hIcon = icon;
    let wide: Vec<u16> = tip.encode_utf16().collect();
    let n = wide.len().min(nid.szTip.len() - 1);
    nid.szTip[..n].copy_from_slice(&wide[..n]);
    nid
}

/// 添加托盘图标；`callback_msg` 为托盘鼠标事件回调窗口消息。
pub fn add_tray(hwnd: HWND, icon: HICON, callback_msg: u32, tip: &str) -> bool {
    let nid = build_nid(hwnd, icon, tip, callback_msg);
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() }
}

/// 更新托盘图标与悬浮提示（供后续 ticket 切换状态颜色用）。
#[allow(dead_code)]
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
