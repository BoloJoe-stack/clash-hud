//! 应用级共享状态：快照（UI 读）、命令通道（UI → 工作线程）、配置。
//!
//! 线程模型：
//! - 后台工作线程（`worker::spawn`）改 `snapshot` 后调用 [`AppShared::post_update`]（或 `update_snapshot`），
//!   向窗口投递 `WM_APP_UPDATE`，UI 线程收到后重绘；
//! - UI 线程点击开关 → [`AppShared::send_command`] 把 [`Command`] 发进 mpsc 通道，
//!   工作线程从 [`AppShared::poll_command`] 取。

use crate::config::{self, Config, WindowPos};
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// 后台线程通知 UI 重绘。
pub const WM_APP_UPDATE: u32 = 0x8000 + 1;
/// 托盘图标回调消息（lParam 低字为鼠标消息）。
pub const WM_APP_TRAY: u32 = 0x8000 + 2;
/// 单实例激活消息名（RegisterWindowMessageW）。
pub const ACTIVATE_MESSAGE_NAME: &str = "ClashHudActivateMessage";

/// UI 渲染用的状态快照（由后台工作线程每轮刷新，叠加各开关命令的即时回写）。
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// 当前选中节点名；空字符串或 "--" 表示无数据。
    pub node_name: String,
    /// 最近一次延迟（毫秒）；None 显示 "--"。
    pub delay_ms: Option<u32>,
    /// 自动切换开关状态。
    pub auto_switch: bool,
    /// 系统代理开关状态（真实值由 worker 每轮从注册表读取，不写进 config）。
    pub system_proxy: bool,
    /// Clash Verge 主程序是否在运行（worker 每轮按进程名枚举刷新；false 时置灰「自动切换」「系统代理」）。
    pub clash_running: bool,
    /// 状态行文字（优先级规则见 SPEC）。
    pub status: String,
    /// 外部控制端口是否可达（T2 填）。
    pub port_reachable: bool,
    /// 是否正在切换候选节点（T2 填，可用于显示「切换中」）。
    pub switching: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            node_name: "--".to_string(),
            delay_ms: None,
            auto_switch: true,
            system_proxy: false,
            clash_running: true,
            status: "监控中".to_string(),
            port_reachable: true,
            switching: false,
        }
    }
}

impl Snapshot {
    /// 系统代理开关是否可点（Clash 未运行时置灰）。
    pub fn system_proxy_enabled(&self) -> bool {
        self.clash_running
    }

    /// 自动切换开关是否可点（Clash 未运行时暂停）。
    pub fn auto_switch_enabled(&self) -> bool {
        self.clash_running
    }
}

/// UI → 后台工作线程的命令。T2–T5 消费。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Command {
    /// 用户点了「自动切换」，参数为目标状态。
    ToggleAutoSwitch(bool),
    /// 用户点了「系统代理」，参数为 UI 侧目标状态（worker 以注册表真实值取反为准）。
    ToggleSystemProxy(bool),
    /// 用户点了「Clash」，参数为 UI 侧目标状态（true=启动；worker 以执行时真实运行态为准取反）。
    ToggleClash(bool),
    /// 立即执行一轮检测。
    RefreshNow,
    /// 请求退出（保存配置、清理托盘）。
    Exit,
}

pub struct AppShared {
    pub snapshot: Mutex<Snapshot>,
    pub config: Mutex<Config>,
    pub config_path: PathBuf,
    cmd_tx: Sender<Command>,
    /// 留给后台工作线程接收命令（`worker` 轮询）。
    cmd_rx: Mutex<Receiver<Command>>,
    hwnd: AtomicIsize,
}

impl AppShared {
    pub fn new(config: Config, config_path: PathBuf) -> Arc<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let snapshot = Snapshot {
            auto_switch: config.auto_switch,
            ..Snapshot::default()
        };
        Arc::new(Self {
            snapshot: Mutex::new(snapshot),
            config: Mutex::new(config),
            config_path,
            cmd_tx,
            cmd_rx: Mutex::new(cmd_rx),
            hwnd: AtomicIsize::new(0),
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 修改快照并向 UI 线程投递重绘消息。
    pub fn update_snapshot<F: FnOnce(&mut Snapshot)>(&self, f: F) -> Snapshot {
        let snap = {
            let mut guard = self.snapshot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            f(&mut guard);
            guard.clone()
        };
        self.post_update();
        snap
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd.store(hwnd.0 as isize, Ordering::Release);
    }

    pub fn clear_hwnd(&self) {
        self.hwnd.store(0, Ordering::Release);
    }

    pub fn hwnd(&self) -> Option<HWND> {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw == 0 {
            None
        } else {
            Some(HWND(raw as *mut core::ffi::c_void))
        }
    }

    pub fn post_update(&self) {
        if let Some(hwnd) = self.hwnd() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn send_command(&self, cmd: Command) -> bool {
        self.cmd_tx.send(cmd).is_ok()
    }

    /// 工作线程取命令（非阻塞）。
    pub fn poll_command(&self) -> Option<Command> {
        self.cmd_rx
            .lock()
            .ok()
            .and_then(|rx| rx.try_recv().ok())
    }

    pub fn set_window_pos(&self, pos: WindowPos) {
        let mut cfg = self.config.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        cfg.window_pos = pos;
    }

    pub fn set_auto_switch(&self, value: bool) {
        let mut cfg = self.config.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        cfg.auto_switch = value;
    }

    pub fn save_config(&self) -> std::io::Result<()> {
        let cfg = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        config::save(&self.config_path, &cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn new_shares_config_and_auto_switch() {
        let mut cfg = Config::default();
        cfg.auto_switch = false;
        let shared = AppShared::new(cfg, PathBuf::from("unused.json"));
        let snap = shared.snapshot();
        assert!(!snap.auto_switch);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
        assert!(snap.clash_running);
    }

    #[test]
    fn command_channel_roundtrip() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        assert!(shared.send_command(Command::ToggleAutoSwitch(false)));
        assert!(shared.send_command(Command::RefreshNow));
        assert_eq!(shared.poll_command(), Some(Command::ToggleAutoSwitch(false)));
        assert_eq!(shared.poll_command(), Some(Command::RefreshNow));
        assert_eq!(shared.poll_command(), None);
    }

    #[test]
    fn update_snapshot_mutates() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let snap = shared.update_snapshot(|s| {
            s.node_name = "香港 01".into();
            s.delay_ms = Some(72);
            s.auto_switch = false;
        });
        assert_eq!(snap.node_name, "香港 01");
        assert_eq!(snap.delay_ms, Some(72));
        assert!(!snap.auto_switch);
        assert_eq!(shared.snapshot(), snap);
    }
}
