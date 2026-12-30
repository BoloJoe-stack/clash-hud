//! Clash Verge 主程序（`clash-verge.exe`）进程检测与启停（#4）。
//!
//! 口径（见 SPEC「系统代理与进程控制」）：
//! - 是否运行：用 `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` 枚举进程，
//!   大小写不敏感匹配 `clash-verge.exe`；枚举失败按「未运行」处理并记 WARN（同一错误只记一次）；
//! - 启动：`ShellExecuteW` 以普通 GUI 方式启动配置的 exe 路径（工作目录取 exe 所在目录）；
//! - 停止：只处理枚举到的 `clash-verge.exe` PID —— 先向这些 PID 的顶层窗口投递 `WM_CLOSE`
//!   等待优雅退出（约 2.5 秒），仍未退出的按 PID `OpenProcess(PROCESS_TERMINATE)` +
//!   `TerminateProcess`；绝不使用 `taskkill /IM` 之类按映像名通配结束；
//! - `verge-mihomo.exe` 是 Clash Verge 的子进程，主程序退出后随之退出，不单独处理。
//!
//! 可测试性：系统 API 调用集中在底层函数，`stop_all_with` / `start_with` 允许注入闭包，
//! 单元测试用替身验证顺序、超时回退与 PID 过滤，不碰真实进程。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use windows::core::{w, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    SW_SHOWNORMAL, WM_CLOSE,
};

use crate::log;

/// 目标进程映像名（大小写不敏感匹配）。
pub const PROCESS_NAME: &str = "clash-verge.exe";

/// 优雅关闭等待上限：投递 `WM_CLOSE` 后最多等待这么久，仍未退出则强制结束。
const GRACEFUL_TIMEOUT: Duration = Duration::from_millis(2500);
/// 等待期间的轮询步进。
const GRACEFUL_STEP: Duration = Duration::from_millis(100);
/// 强制结束后复核是否存活的等待时间。
const FORCE_CONFIRM_WAIT: Duration = Duration::from_millis(100);

/// 最近一次进程枚举失败信息（用于日志去重；枚举恢复后清空）。
static LAST_ENUM_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// 停止流程的时间参数（默认值用于生产；单测可缩短/用空 sleep 加速）。
#[derive(Debug, Clone, Copy)]
pub struct StopTiming {
    pub graceful_timeout: Duration,
    pub poll_step: Duration,
    pub confirm_wait: Duration,
}

impl Default for StopTiming {
    fn default() -> Self {
        Self {
            graceful_timeout: GRACEFUL_TIMEOUT,
            poll_step: GRACEFUL_STEP,
            confirm_wait: FORCE_CONFIRM_WAIT,
        }
    }
}

/// `clash-verge.exe` 是否在运行（只读枚举；失败按未运行处理并记 WARN 去重）。
pub fn is_running() -> bool {
    !pids().is_empty()
}

/// 按进程名枚举当前所有 `clash-verge.exe` 的 PID（只读）。
pub fn pids() -> Vec<u32> {
    match enumerate_processes() {
        Ok(entries) => {
            if let Ok(mut guard) = LAST_ENUM_ERROR.lock() {
                *guard = None;
            }
            filter_process_entries(&entries, PROCESS_NAME)
        }
        Err(err) => {
            let changed = match LAST_ENUM_ERROR.lock() {
                Ok(mut guard) => {
                    let changed = guard.as_deref() != Some(err.as_str());
                    *guard = Some(err.clone());
                    changed
                }
                Err(_) => true,
            };
            if changed {
                log::warn(&format!("枚举进程失败，按 Clash 未运行处理：{err}"));
            }
            Vec::new()
        }
    }
}

/// 正在运行的 `clash-verge.exe` 的完整映像路径（自动探测 `clash_exe_path` 用）。
/// 未运行或取不到（权限等）返回 `None`。
pub fn running_exe_path() -> Option<String> {
    for pid in pids() {
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                continue;
            };
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(handle);
            if ok && len > 0 {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                if !path.is_empty() {
                    return Some(path);
                }
            }
        }
    }
    None
}

/// 从 `(pid, 映像名)` 列表里按映像名过滤（大小写不敏感，精确匹配文件名）。
pub fn filter_process_entries(entries: &[(u32, String)], target_name: &str) -> Vec<u32> {
    entries
        .iter()
        .filter(|(_, name)| name.eq_ignore_ascii_case(target_name))
        .map(|(pid, _)| *pid)
        .collect()
}

/// 启动 Clash Verge 主程序（普通 GUI 方式；路径不存在/启动失败返回可读 `Err`）。
pub fn start(exe_path: &str) -> Result<(), String> {
    start_with(exe_path, shell_execute_start)
}

/// 以字符串形式拼接 PID 列表（日志/错误文本用）。
pub fn format_pids(pids: &[u32]) -> String {
    if pids.is_empty() {
        "--".to_string()
    } else {
        pids.iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// 结束当前所有 `clash-verge.exe` 进程（先优雅、后按 PID 强制；只碰枚举到的 PID）。
///
/// 返回本次枚举并处理过的 PID 列表（未运行返回空表）。
pub fn stop_all() -> Result<Vec<u32>, String> {
    stop_all_with(
        pids,
        post_close_to_pids,
        terminate_pid,
        std::thread::sleep,
        StopTiming::default(),
    )
}

/// `start` 的可注入实现：先校验路径，再交给 `launch(可执行文件路径, 工作目录)`。
fn start_with<F>(exe_path: &str, launch: F) -> Result<(), String>
where
    F: FnOnce(&str, Option<&Path>) -> Result<(), String>,
{
    let trimmed = exe_path.trim();
    if trimmed.is_empty() {
        return Err("Clash Verge 可执行文件路径为空".to_string());
    }
    let path = Path::new(trimmed);
    if !path.is_file() {
        return Err(format!("找不到 Clash Verge 可执行文件：{trimmed}"));
    }
    launch(trimmed, path.parent())
}

/// 用 `ShellExecuteW` 以普通 GUI 方式启动目标 exe；工作目录取 exe 所在目录。
fn shell_execute_start(exe_path: &str, work_dir: Option<&Path>) -> Result<(), String> {
    let file_w = wide(exe_path);
    let dir_w = work_dir
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| wide(&d.to_string_lossy()));
    let dir_param = match &dir_w {
        Some(d) => PCWSTR(d.as_ptr()),
        None => PCWSTR::null(),
    };
    let ret = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(file_w.as_ptr()),
            None::<&PCWSTR>,
            dir_param,
            SW_SHOWNORMAL,
        )
    };
    let code = ret.0 as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!(
            "启动 Clash Verge 失败：{}（ShellExecuteW 返回 {code}）",
            describe_shell_exec_code(code)
        ))
    }
}

/// `ShellExecuteW` 返回值（≤32 为错误码）的可读说明。
fn describe_shell_exec_code(code: isize) -> String {
    let text = match code {
        0 => "内存或系统资源不足",
        2 => "找不到指定的文件",
        3 => "找不到指定的路径",
        5 => "拒绝访问",
        26 => "共享冲突",
        27 => "文件关联不完整",
        28 => "DDE 操作超时",
        29 => "DDE 操作失败",
        30 => "DDE 操作忙",
        31 => "没有关联的应用程序",
        32 => "找不到所需的 DLL",
        _ => "未知错误",
    };
    format!("{text}（错误码 {code}）")
}

/// 枚举进程表，返回 `(pid, 映像名)` 列表（只读快照）。
fn enumerate_processes() -> Result<Vec<(u32, String)>, String> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|err| format!("CreateToolhelp32Snapshot 失败: {err}"))?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut result = Vec::new();
        let first = Process32FirstW(snapshot, &mut entry);
        if let Err(err) = first {
            let _ = CloseHandle(snapshot);
            return Err(format!("Process32FirstW 失败: {err}"));
        }
        loop {
            result.push((entry.th32ProcessID, entry_name(&entry.szExeFile)));
            if Process32NextW(snapshot, &mut entry).is_err() {
                break;
            }
        }
        let _ = CloseHandle(snapshot);
        Ok(result)
    }
}

/// 从 `szExeFile`（NUL 结尾的 UTF-16）取出映像名。
fn entry_name(raw: &[u16]) -> String {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    String::from_utf16_lossy(&raw[..end])
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 向目标 PID 的顶层窗口投递 `WM_CLOSE`，返回成功投递的窗口数。
///
/// 只选可见窗口或带标题的窗口（Clash Verge 隐藏到托盘时主窗口仍带标题），
/// 避免误触无标题的辅助窗口。
fn post_close_to_pids(pids: &[u32]) -> usize {
    if pids.is_empty() {
        return 0;
    }
    struct EnumCtx {
        pids: Vec<u32>,
        hwnds: Vec<HWND>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
        if ctx.pids.contains(&pid) {
            let visible = IsWindowVisible(hwnd).as_bool();
            let has_title = GetWindowTextLengthW(hwnd) > 0;
            if visible || has_title {
                ctx.hwnds.push(hwnd);
            }
        }
        BOOL(1)
    }

    let mut ctx = EnumCtx {
        pids: pids.to_vec(),
        hwnds: Vec::new(),
    };
    unsafe {
        if let Err(err) = EnumWindows(
            Some(enum_proc),
            LPARAM(&mut ctx as *mut EnumCtx as isize),
        ) {
            log::warn(&format!("枚举 Clash Verge 顶层窗口失败: {err}"));
            return 0;
        }
        let mut posted = 0usize;
        for hwnd in ctx.hwnds {
            match PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) {
                Ok(()) => posted += 1,
                Err(err) => log::warn(&format!("向 Clash Verge 窗口发送 WM_CLOSE 失败: {err}")),
            }
        }
        posted
    }
}

/// 按 PID 强制结束进程（`PROCESS_TERMINATE` + `TerminateProcess`）。
fn terminate_pid(pid: u32) -> Result<(), String> {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, false, pid)
            .map_err(|err| format!("打开进程 PID {pid} 失败: {err}"))?;
        let result = TerminateProcess(handle, 1);
        let _ = CloseHandle(handle);
        result.map_err(|err| format!("强制结束进程 PID {pid} 失败: {err}"))
    }
}

/// `stop_all` 的可注入实现。
///
/// - `list`：枚举当前 `clash-verge.exe` PID；
/// - `post_close`：向给定 PID 的窗口投递 `WM_CLOSE`，返回成功投递的窗口数；
/// - `terminate`：按 PID 强制结束；
/// - `sleep`：等待（单测可传空实现）；
/// - 只对**首次枚举到的 PID** 做优雅/强制处理，期间新出现的 `clash-verge.exe` 不碰。
fn stop_all_with<List, PostClose, Terminate, Sleep>(
    mut list: List,
    post_close: PostClose,
    mut terminate: Terminate,
    mut sleep: Sleep,
    timing: StopTiming,
) -> Result<Vec<u32>, String>
where
    List: FnMut() -> Vec<u32>,
    PostClose: FnOnce(&[u32]) -> usize,
    Terminate: FnMut(u32) -> Result<(), String>,
    Sleep: FnMut(Duration),
{
    let targets = list();
    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let windows = post_close(&targets);
    if windows > 0 {
        let step_ms = timing.poll_step.as_millis().max(1);
        let steps = (timing.graceful_timeout.as_millis() / step_ms).max(1) as u32;
        for _ in 0..steps {
            sleep(timing.poll_step);
            let alive = list();
            if !targets.iter().any(|pid| alive.contains(pid)) {
                return Ok(targets);
            }
        }
    }

    // 优雅关闭未生效（或没有可投递窗口）：只对最初枚举到的 PID 按 PID 强制结束
    let alive = list();
    let mut errors = Vec::new();
    for &pid in targets.iter().filter(|pid| alive.contains(pid)) {
        if let Err(err) = terminate(pid) {
            errors.push(err);
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "强制结束 clash-verge.exe 失败: {}",
            errors.join("；")
        ));
    }

    // 复核：确认目标 PID 都已退出
    sleep(timing.confirm_wait);
    let after = list();
    let leftover: Vec<u32> = targets
        .iter()
        .copied()
        .filter(|pid| after.contains(pid))
        .collect();
    if !leftover.is_empty() {
        return Err(format!(
            "强制结束 clash-verge.exe 后进程仍存活（PID {}）",
            format_pids(&leftover)
        ));
    }
    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn fast_timing() -> StopTiming {
        StopTiming {
            graceful_timeout: Duration::from_millis(5),
            poll_step: Duration::from_millis(1),
            confirm_wait: Duration::from_millis(0),
        }
    }

    #[test]
    fn entry_name_stops_at_nul() {
        let raw: Vec<u16> = "clash-verge.exe\0ignored"
            .encode_utf16()
            .collect();
        assert_eq!(entry_name(&raw), "clash-verge.exe");
        let full: Vec<u16> = "abc".encode_utf16().collect();
        assert_eq!(entry_name(&full), "abc");
    }

    #[test]
    fn filter_matches_process_name_case_insensitively_and_exactly() {
        let entries = vec![
            (10, "clash-verge.exe".to_string()),
            (20, "Clash-Verge.EXE".to_string()),
            (30, "verge-mihomo.exe".to_string()),
            (40, "clash-verge-helper.exe".to_string()),
            (50, "clash-verge.exe.bak".to_string()),
            (60, " clash-verge.exe".to_string()),
        ];
        assert_eq!(filter_process_entries(&entries, PROCESS_NAME), vec![10, 20]);
    }

    #[test]
    fn stop_returns_early_when_no_process() {
        let closed = Rc::new(RefCell::new(false));
        let closed_c = closed.clone();
        let terminated = Rc::new(RefCell::new(Vec::new()));
        let terminated_c = terminated.clone();
        let result = stop_all_with(
            Vec::new,
            move |_pids| {
                *closed_c.borrow_mut() = true;
                1
            },
            move |pid| {
                terminated_c.borrow_mut().push(pid);
                Ok(())
            },
            |_| {},
            fast_timing(),
        );
        assert_eq!(result, Ok(Vec::new()));
        assert!(!*closed.borrow());
        assert!(terminated.borrow().is_empty());
    }

    #[test]
    fn stop_graceful_close_succeeds_without_force() {
        let after_close = Rc::new(RefCell::new(false));
        let after_close_c = after_close.clone();
        let terminated = Rc::new(RefCell::new(Vec::new()));
        let terminated_c = terminated.clone();
        let closed_pids = Rc::new(RefCell::new(Vec::new()));
        let closed_pids_c = closed_pids.clone();
        let result = stop_all_with(
            move || {
                if after_close_c.borrow().clone() {
                    Vec::new()
                } else {
                    vec![100, 200]
                }
            },
            move |pids| {
                *closed_pids_c.borrow_mut() = pids.to_vec();
                *after_close.borrow_mut() = true;
                2
            },
            move |pid| {
                terminated_c.borrow_mut().push(pid);
                Ok(())
            },
            |_| {},
            fast_timing(),
        );
        assert_eq!(result, Ok(vec![100, 200]));
        assert_eq!(*closed_pids.borrow(), vec![100, 200]);
        assert!(terminated.borrow().is_empty());
    }

    #[test]
    fn stop_falls_back_to_force_after_graceful_timeout() {
        let alive = Rc::new(RefCell::new(vec![100u32, 200u32]));
        let alive_l = alive.clone();
        let alive_t = alive.clone();
        let terminated = Rc::new(RefCell::new(Vec::new()));
        let terminated_t = terminated.clone();
        let result = stop_all_with(
            move || alive_l.borrow().clone(),
            |_pids| 1,
            move |pid| {
                terminated_t.borrow_mut().push(pid);
                alive_t.borrow_mut().retain(|p| *p != pid);
                Ok(())
            },
            |_| {},
            fast_timing(),
        );
        assert_eq!(result, Ok(vec![100, 200]));
        assert_eq!(*terminated.borrow(), vec![100, 200]);
    }

    #[test]
    fn stop_uses_force_immediately_when_no_windows() {
        let alive = Rc::new(RefCell::new(vec![100u32]));
        let alive_l = alive.clone();
        let alive_t = alive.clone();
        let sleeps = Rc::new(RefCell::new(0u32));
        let sleeps_c = sleeps.clone();
        let terminated = Rc::new(RefCell::new(Vec::new()));
        let terminated_t = terminated.clone();
        let result = stop_all_with(
            move || alive_l.borrow().clone(),
            |_pids| 0,
            move |pid| {
                terminated_t.borrow_mut().push(pid);
                alive_t.borrow_mut().retain(|p| *p != pid);
                Ok(())
            },
            move |_| *sleeps_c.borrow_mut() += 1,
            fast_timing(),
        );
        assert_eq!(result, Ok(vec![100]));
        assert_eq!(*terminated.borrow(), vec![100]);
        // 只应有一次复核等待，没有 2.5 秒的优雅等待循环
        assert_eq!(*sleeps.borrow(), 1);
    }

    #[test]
    fn stop_only_touches_initially_enumerated_pids() {
        // 首次枚举 [100, 200]；之后出现无关的 clash-verge PID 999 —— 不应被结束
        let first = Rc::new(RefCell::new(true));
        let first_c = first.clone();
        let alive = Rc::new(RefCell::new(vec![100u32, 200u32, 999u32]));
        let alive_l = alive.clone();
        let alive_t = alive.clone();
        let terminated = Rc::new(RefCell::new(Vec::new()));
        let terminated_t = terminated.clone();
        let result = stop_all_with(
            move || {
                if first_c.replace(false) {
                    vec![100, 200]
                } else {
                    alive_l.borrow().clone()
                }
            },
            |_pids| 0,
            move |pid| {
                terminated_t.borrow_mut().push(pid);
                alive_t.borrow_mut().retain(|p| *p != pid);
                Ok(())
            },
            |_| {},
            fast_timing(),
        );
        assert_eq!(result, Ok(vec![100, 200]));
        assert_eq!(*terminated.borrow(), vec![100, 200]);
        assert!(!terminated.borrow().contains(&999));
        assert!(alive.borrow().contains(&999));
    }

    #[test]
    fn stop_reports_error_when_terminate_fails() {
        let alive = Rc::new(RefCell::new(vec![100u32]));
        let alive_l = alive.clone();
        let result = stop_all_with(
            move || alive_l.borrow().clone(),
            |_pids| 0,
            |pid| Err(format!("拒绝访问 PID {pid}")),
            |_| {},
            fast_timing(),
        );
        let err = result.unwrap_err();
        assert!(err.contains("拒绝访问 PID 100"));
    }

    #[test]
    fn stop_reports_error_when_process_survives_force() {
        let result = stop_all_with(
            || vec![100],
            |_pids| 0,
            |_pid| Ok(()),
            |_| {},
            fast_timing(),
        );
        let err = result.unwrap_err();
        assert!(err.contains("仍存活"));
        assert!(err.contains("100"));
    }

    #[test]
    fn start_rejects_empty_and_missing_path_without_launching() {
        let launched = Rc::new(RefCell::new(false));
        let launched_c = launched.clone();
        let err = start_with("   ", move |_, _| {
            *launched_c.borrow_mut() = true;
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("为空"));
        assert!(!*launched.borrow());

        let launched2 = Rc::new(RefCell::new(false));
        let launched2_c = launched2.clone();
        let err = start_with(
            r"Z:\definitely-not-exist\clash-verge.exe",
            move |_, _| {
                *launched2_c.borrow_mut() = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("找不到 Clash Verge 可执行文件"));
        assert!(!*launched2.borrow());
    }

    #[test]
    fn start_passes_exe_path_and_work_dir_to_launcher() {
        // 用当前测试可执行文件冒充目标 exe：只校验路径与工作目录透传，不真正启动
        let current = std::env::current_exe().expect("current_exe");
        let current_str = current.to_string_lossy().to_string();
        let seen = Rc::new(RefCell::new(None::<(String, Option<std::path::PathBuf>)>));
        let seen_c = seen.clone();
        let result = start_with(&current_str, move |exe, dir| {
            *seen_c.borrow_mut() = Some((exe.to_string(), dir.map(|d| d.to_path_buf())));
            Ok(())
        });
        assert_eq!(result, Ok(()));
        let (exe, dir) = seen.borrow().clone().expect("launcher called");
        assert_eq!(exe, current_str);
        assert_eq!(dir, current.parent().map(|d| d.to_path_buf()));
    }

    #[test]
    fn start_propagates_launcher_error() {
        let current = std::env::current_exe().expect("current_exe");
        let err = start_with(&current.to_string_lossy(), |_, _| {
            Err("模拟启动失败".to_string())
        })
        .unwrap_err();
        assert_eq!(err, "模拟启动失败");
    }
}
