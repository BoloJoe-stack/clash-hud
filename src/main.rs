//! clash-hud：Clash Verge（mihomo）节点监控桌面挂件。
//!
//! T1「挂件壳」：单实例 → 读配置 → 建无边框圆角置顶窗口 + 托盘 → 消息循环 → 退出保存。

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod autodetect;
mod clash_proc;
mod config;
mod log;
mod mihomo;
mod monitor;
mod sysproxy;
mod tray;
mod window;
mod worker;

use app::{AppShared, Command};
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, RegisterWindowMessageW};

fn main() {
    unsafe {
        let _ = CoInitializeEx(
            None,
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        );
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // 单实例：命名互斥量。已是第二实例 → 通知已有窗口激活后立即退出。
    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\ClashHud.SingleInstance")) };
    let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_running {
        activate_existing();
        return;
    }

    let dir = config::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    log::init(dir.join(log::LOG_FILE_NAME));

    // GUI 子系统无控制台：panic 也写入日志，便于排查
    std::panic::set_hook(Box::new(|info| {
        log::error(&format!("panic: {info}"));
    }));

    log::info(&format!(
        "clash-hud {} 启动（pid {}）",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    ));

    // 默认窗口位置需按屏幕工作区与 DPI 计算
    let (fallback_pos, _, _) = window::initial_placement();

    let path = dir.join(config::CONFIG_FILE_NAME);
    let outcome = config::load_or_create(&path, fallback_pos);
    for warning in &outcome.warnings {
        log::warn(warning);
    }
    if let Some(bad) = &outcome.bad_backup {
        log::warn(&format!("坏配置已备份到 {}", bad.display()));
    }
    if outcome.wrote_file {
        log::info(&format!("已写入配置文件 {}", path.display()));
    }

    // 首次使用尽量免手填：从 Clash Verge 本地配置自动读取 controller/secret/mixed-port，
    // 并探测 clash-verge.exe 路径；只填空值/仍是默认值的项（用户显式改过的不覆盖）。
    let mut config = outcome.config;
    for note in autodetect::apply(&mut config) {
        log::info(&format!("自动探测：{note}"));
    }

    let shared = AppShared::new(config, path);

    // 初始快照如实反映 Clash Verge 是否在运行（只读进程枚举，不拉起 Clash）；
    // 工作线程随后每轮继续刷新。
    let clash_running = clash_proc::is_running();
    if !clash_running {
        shared.update_snapshot(|s| {
            s.clash_running = false;
            s.port_reachable = false;
            s.status = worker::STATUS_CLASH_NOT_RUNNING.to_string();
        });
    }

    // 后台工作线程：周期探测 mihomo 控制端口并更新 Snapshot（退出时通知并 join）
    let worker = worker::spawn(shared.clone());

    match window::run(shared.clone()) {
        Ok(()) => {}
        Err(err) => {
            log::error(&format!("窗口运行失败: {err}"));
        }
    }

    // 通知工作线程退出并等待其结束（HTTP 超时有上限，不会长期挂住进程）
    shared.send_command(Command::Exit);
    if worker.join().is_err() {
        log::warn("后台工作线程异常结束");
    }

    // 兜底保存（正常退出路径已在托盘「退出」时保存过）
    if let Err(err) = shared.save_config() {
        log::warn(&format!("退出时保存配置失败: {err}"));
    }
    log::info("clash-hud 退出");

    // 保持互斥量句柄存活到进程结束
    drop(mutex);
    unsafe {
        CoUninitialize();
    }
}

/// 第二实例：等待已有实例的主窗口出现，投递激活消息（把窗口唤到前台）。
fn activate_existing() {
    unsafe {
        let activate_name = windows::core::HSTRING::from(app::ACTIVATE_MESSAGE_NAME);
        let msg = RegisterWindowMessageW(&activate_name);
        for _ in 0..60 {
            if let Ok(hwnd) = FindWindowW(w!("ClashHudMainWindow"), None::<&windows::core::PCWSTR>) {
                if !hwnd.0.is_null() {
                    let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
