//! Windows 系统代理开关：读写
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` 的
//! `ProxyEnable`（DWORD，非 0 视为开）与 `ProxyServer`（REG_SZ，`127.0.0.1:<proxy_port>`），
//! 写完后调用 `InternetSetOptionW` 并广播 `WM_SETTINGCHANGE` 让系统立即刷新。
//!
//! 口径（见 SPEC「系统代理与进程控制」）：
//! - 开关状态只以注册表 `ProxyEnable` 真实值为准，不凭配置猜，也不写进 config；
//! - 关闭时只写 `ProxyEnable=0`，`ProxyServer` 保留原值；
//! - 读取失败按「关闭」处理并记日志（同一错误只记一次，避免每轮刷屏）；
//! - 写入失败返回 `Err(可读原因)`，调用方负责在状态行提示。

use std::sync::Mutex;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, LPARAM, WPARAM};
use windows::Win32::Networking::WinInet::{
    InternetSetOptionW, INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_DWORD_BIG_ENDIAN, REG_EXPAND_SZ, REG_NONE,
    REG_QWORD, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

use crate::log;

/// 系统代理注册表键（HKCU 下）。`w!` 宏只接受字面量，代码中直接写同名字面量；
/// 常量供日志/后续 ticket（#4）引用与文档化。
#[allow(dead_code)]
pub const PROXY_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
/// 开关值名（DWORD，非 0 = 开）。
#[allow(dead_code)]
pub const PROXY_ENABLE_VALUE: &str = "ProxyEnable";
/// 代理服务器值名（REG_SZ）。
#[allow(dead_code)]
pub const PROXY_SERVER_VALUE: &str = "ProxyServer";
/// 代理服务器主机（固定本机）。
pub const PROXY_HOST: &str = "127.0.0.1";

/// 读取到的系统代理状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyState {
    /// `ProxyEnable` 非 0。
    pub enabled: bool,
    /// `ProxyServer` 原始字符串（缺失或读取失败为 `None`）。
    pub server: Option<String>,
}

/// 读取系统代理真实状态（`ProxyEnable` 是否非 0；同时带出 `ProxyServer`）。
///
/// 读失败返回 `Err(可读原因)`；`ProxyEnable` 值缺失视为关闭（`Ok(false)`）。
pub fn state() -> Result<ProxyState, String> {
    unsafe {
        let mut hkey = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"),
            None,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if status != ERROR_SUCCESS {
            return Err(format_reg_error(
                "打开注册表键 Internet Settings 失败",
                status.0,
            ));
        }

        let enable_result = read_enable(&hkey);
        // ProxyServer 仅作附带信息，读失败不影响开关判定
        let server = read_string(&hkey, w!("ProxyServer")).unwrap_or(None);
        let _ = RegCloseKey(hkey);

        let enabled = enable_result?;
        Ok(ProxyState { enabled, server })
    }
}

/// 系统代理开关是否开启（只认 `ProxyEnable` 非 0）。
///
/// 读取失败按关闭处理并记 WARN 日志（同一错误文本只记一次；恢复正常后重置）。
pub fn is_enabled() -> bool {
    match state() {
        Ok(st) => {
            if let Ok(mut guard) = LAST_READ_ERROR.lock() {
                *guard = None;
            }
            st.enabled
        }
        Err(err) => {
            let changed = match LAST_READ_ERROR.lock() {
                Ok(mut guard) => {
                    let changed = guard.as_deref() != Some(err.as_str());
                    *guard = Some(err.clone());
                    changed
                }
                Err(_) => true,
            };
            if changed {
                log::warn(&format!("读取系统代理状态失败，按关闭处理：{err}"));
            }
            false
        }
    }
}

/// 写入系统代理并通知系统刷新，返回写后重新读取确认的结果。
///
/// - `enabled = true`：先写 `ProxyServer = "127.0.0.1:<port>"`（REG_SZ），再写 `ProxyEnable = 1`；
/// - `enabled = false`：只写 `ProxyEnable = 0`（`ProxyServer` 保留）；
/// - 写完后重新读取注册表确认 `ProxyEnable` 与目标一致，不一致视为失败；
/// - 最后调用 `InternetSetOptionW(SETTINGS_CHANGED / REFRESH)` 并广播
///   `WM_SETTINGCHANGE("WinInetSettings")`；
/// - 任何一步写失败都返回 `Err(可读原因)`。
///
/// 供 #4 或外部直接调用（一步到位）。工作线程用拆分版 [`write_enabled`] +
/// [`notify_system_changed`]，先回写 UI 快照再广播，避免广播耗时拖慢开关观感。
#[allow(dead_code)]
pub fn set_enabled(enabled: bool, port: u16) -> Result<(), String> {
    write_enabled(enabled, port)?;
    notify_system_changed();
    Ok(())
}

/// 写注册表并重新读取校验（不通知系统刷新；成功后调用 [`notify_system_changed`]）。
pub fn write_enabled(enabled: bool, port: u16) -> Result<(), String> {
    let server = proxy_server_for(port);
    unsafe {
        let mut hkey = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"),
            None,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if status != ERROR_SUCCESS {
            return Err(format_reg_error(
                "打开注册表键 Internet Settings 失败",
                status.0,
            ));
        }

        let write_result = (|| -> Result<(), String> {
            if enabled {
                // 先写 ProxyServer 再开开关，避免出现「已启用但服务器还是旧值」
                let server_bytes = encode_utf16le(&server);
                write_value(
                    &hkey,
                    w!("ProxyServer"),
                    REG_SZ,
                    &server_bytes,
                    "写入 ProxyServer 失败",
                )?;
                write_value(
                    &hkey,
                    w!("ProxyEnable"),
                    REG_DWORD,
                    &1u32.to_le_bytes(),
                    "写入 ProxyEnable 失败",
                )?;
            } else {
                write_value(
                    &hkey,
                    w!("ProxyEnable"),
                    REG_DWORD,
                    &0u32.to_le_bytes(),
                    "写入 ProxyEnable 失败",
                )?;
            }
            Ok(())
        })();
        let _ = RegCloseKey(hkey);
        write_result?;
    }

    // 写后重新读取确认
    let actual = state()?;
    if actual.enabled != enabled {
        return Err(format!(
            "写入后校验失败：ProxyEnable 期望 {}，实际 {}",
            if enabled { 1 } else { 0 },
            if actual.enabled { 1 } else { 0 }
        ));
    }

    Ok(())
}

/// `ProxyServer` 值：`127.0.0.1:<port>`。
pub fn proxy_server_for(port: u16) -> String {
    format!("{PROXY_HOST}:{port}")
}

/// 解析 `ProxyEnable` 原始值（按注册表类型兼容 DWORD / QWORD / 字符串）。
///
/// 纯逻辑，便于单测；不访问注册表。
pub fn parse_enable_value(value_type: u32, data: &[u8]) -> Result<bool, String> {
    match REG_VALUE_TYPE(value_type) {
        REG_DWORD => {
            if data.len() < 4 {
                return Err(format!(
                    "ProxyEnable 的 DWORD 数据长度不足（{} 字节）",
                    data.len()
                ));
            }
            Ok(u32::from_le_bytes([data[0], data[1], data[2], data[3]]) != 0)
        }
        REG_DWORD_BIG_ENDIAN => {
            if data.len() < 4 {
                return Err(format!(
                    "ProxyEnable 的 DWORD 数据长度不足（{} 字节）",
                    data.len()
                ));
            }
            Ok(u32::from_be_bytes([data[0], data[1], data[2], data[3]]) != 0)
        }
        REG_QWORD => {
            if data.len() < 8 {
                return Err(format!(
                    "ProxyEnable 的 QWORD 数据长度不足（{} 字节）",
                    data.len()
                ));
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(u64::from_le_bytes(bytes) != 0)
        }
        REG_SZ | REG_EXPAND_SZ => {
            let text = decode_utf16le(data);
            let trimmed = text.trim();
            let lower = trimmed.to_ascii_lowercase();
            match lower.as_str() {
                "" | "0" | "false" | "no" | "off" => Ok(false),
                "1" | "true" | "yes" | "on" => Ok(true),
                _ => match trimmed.parse::<u64>() {
                    Ok(n) => Ok(n != 0),
                    Err(_) => Err(format!("无法解析 ProxyEnable 字符串值: {trimmed:?}")),
                },
            }
        }
        REG_NONE => Ok(false),
        other => Err(format!("不支持的 ProxyEnable 值类型: {}", other.0)),
    }
}

/// UTF-16LE 字节解码为字符串（遇到 NUL 截止；奇数尾字节忽略）。
pub fn decode_utf16le(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// 字符串编码为带结尾 NUL 的 UTF-16LE 字节（REG_SZ 用）。
pub fn encode_utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(|u| u.to_le_bytes())
        .collect()
}

static LAST_READ_ERROR: Mutex<Option<String>> = Mutex::new(None);

unsafe fn read_raw(hkey: &HKEY, name: PCWSTR) -> Result<Option<(u32, Vec<u8>)>, u32> {
    let mut ty = REG_VALUE_TYPE(0);
    let mut len: u32 = 0;
    let status = RegQueryValueExW(*hkey, name, None, Some(&mut ty), None, Some(&mut len));
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(status.0);
    }
    // 多留 2 字节余量，防止读取瞬间值变长
    let mut buf = vec![0u8; len as usize + 2];
    let mut len2 = buf.len() as u32;
    let status = RegQueryValueExW(
        *hkey,
        name,
        None,
        Some(&mut ty),
        Some(buf.as_mut_ptr()),
        Some(&mut len2),
    );
    if status != ERROR_SUCCESS {
        return Err(status.0);
    }
    buf.truncate(len2 as usize);
    Ok(Some((ty.0, buf)))
}

unsafe fn read_enable(hkey: &HKEY) -> Result<bool, String> {
    match read_raw(hkey, w!("ProxyEnable")) {
        Ok(Some((ty, data))) => parse_enable_value(ty, &data),
        // 值不存在：Windows 默认即关闭
        Ok(None) => Ok(false),
        Err(code) => Err(format_reg_error("读取 ProxyEnable 失败", code)),
    }
}

unsafe fn read_string(hkey: &HKEY, name: PCWSTR) -> Result<Option<String>, String> {
    match read_raw(hkey, name) {
        Ok(Some((_ty, data))) => Ok(Some(decode_utf16le(&data))),
        Ok(None) => Ok(None),
        Err(code) => Err(format_reg_error("读取注册表字符串值失败", code)),
    }
}

unsafe fn write_value(
    hkey: &HKEY,
    name: PCWSTR,
    value_type: REG_VALUE_TYPE,
    data: &[u8],
    action: &str,
) -> Result<(), String> {
    let status = RegSetValueExW(*hkey, name, None, value_type, Some(data));
    if status != ERROR_SUCCESS {
        return Err(format_reg_error(action, status.0));
    }
    Ok(())
}

fn format_reg_error(action: &str, code: u32) -> String {
    let desc = std::io::Error::from_raw_os_error(code as i32).to_string();
    format!("{action}（错误码 {code}）：{desc}")
}

/// 通知系统代理设置已变更：`InternetSetOption`（两项）+ 广播 `WM_SETTINGCHANGE`。
///
/// 通知失败只记 WARN，不当作写注册表失败（设置值本身已落盘）。
pub fn notify_system_changed() {
    unsafe {
        if let Err(err) =
            InternetSetOptionW(None, INTERNET_OPTION_SETTINGS_CHANGED, None, 0)
        {
            log::warn(&format!(
                "InternetSetOption(INTERNET_OPTION_SETTINGS_CHANGED) 失败: {err}"
            ));
        }
        if let Err(err) = InternetSetOptionW(None, INTERNET_OPTION_REFRESH, None, 0) {
            log::warn(&format!("InternetSetOption(INTERNET_OPTION_REFRESH) 失败: {err}"));
        }

        let mut target: Vec<u16> = "WinInetSettings"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut result: usize = 0;
        let ret = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(target.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            1000,
            Some(&mut result),
        );
        if ret.0 == 0 {
            log::warn("广播 WM_SETTINGCHANGE(WinInetSettings) 失败或无窗口响应");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_enable_accepts_dword_and_qword() {
        assert_eq!(parse_enable_value(REG_DWORD.0, &1u32.to_le_bytes()), Ok(true));
        assert_eq!(parse_enable_value(REG_DWORD.0, &2u32.to_le_bytes()), Ok(true));
        assert_eq!(parse_enable_value(REG_DWORD.0, &0u32.to_le_bytes()), Ok(false));
        assert_eq!(
            parse_enable_value(REG_DWORD_BIG_ENDIAN.0, &1u32.to_be_bytes()),
            Ok(true)
        );
        assert_eq!(
            parse_enable_value(REG_QWORD.0, &5u64.to_le_bytes()),
            Ok(true)
        );
        assert_eq!(
            parse_enable_value(REG_QWORD.0, &0u64.to_le_bytes()),
            Ok(false)
        );
    }

    #[test]
    fn parse_enable_accepts_string_forms() {
        for text in ["1", "true", "TRUE", "yes", "2"] {
            assert_eq!(
                parse_enable_value(REG_SZ.0, &encode_utf16le(text)),
                Ok(true),
                "{text}"
            );
        }
        for text in ["", "0", "false", "No", "off"] {
            assert_eq!(
                parse_enable_value(REG_EXPAND_SZ.0, &encode_utf16le(text)),
                Ok(false),
                "{text:?}"
            );
        }
    }

    #[test]
    fn parse_enable_rejects_bad_data() {
        assert!(parse_enable_value(REG_DWORD.0, &[1, 0]).is_err());
        assert!(parse_enable_value(REG_QWORD.0, &[1, 0, 0, 0]).is_err());
        assert!(parse_enable_value(REG_SZ.0, &encode_utf16le("maybe")).is_err());
        assert!(parse_enable_value(0xFFFF, &[0, 0, 0, 0]).is_err());
        assert_eq!(parse_enable_value(REG_NONE.0, &[]), Ok(false));
    }

    #[test]
    fn utf16le_encode_decode_roundtrip() {
        let bytes = encode_utf16le("127.0.0.1:7897");
        // 结尾 NUL 终止符
        assert_eq!(&bytes[bytes.len() - 2..], &[0, 0]);
        assert_eq!(decode_utf16le(&bytes), "127.0.0.1:7897");

        // NUL 截止；奇数尾字节忽略
        let mut with_garbage = bytes.clone();
        with_garbage.extend_from_slice(&encode_utf16le("tail"));
        assert_eq!(decode_utf16le(&with_garbage), "127.0.0.1:7897");
        assert_eq!(decode_utf16le(&[0x31, 0x00, 0x32]), "1");
    }

    #[test]
    fn proxy_server_for_uses_loopback_and_port() {
        assert_eq!(proxy_server_for(7897), "127.0.0.1:7897");
        assert_eq!(proxy_server_for(1080), "127.0.0.1:1080");
    }
}
