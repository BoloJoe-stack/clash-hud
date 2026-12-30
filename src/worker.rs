//! 后台工作线程：周期探活 mihomo 控制端口、读取「节点选择」当前节点、测延迟并更新快照；
//! 同时每轮读取 Windows 系统代理注册表真实状态（#3）、检测 Clash Verge 进程并执行其启停开关（#4），
//! 并运行自动切换引擎（#5：连续失败判定、并发测候选池、切到最低延迟可用节点、持久化开关）。
//!
//! 状态优先级统一由 `monitor::resolve_status` 决定：
//! Clash 未运行 > 外部控制端口不可用 > 候选池全部不可用 > 短暂提示（已切到 X / 切换失败）> 监控中/已暂停。
//! Clash 未运行时短路（不连 9097），但仍刷新 `system_proxy` 真实值。

use crate::app::{AppShared, Command};
use crate::clash_proc;
use crate::config::Config;
use crate::log;
use crate::mihomo::{self, MihomoClient, MihomoError};
use crate::monitor::{
    self, MihomoController, MonitorState, StatusInputs, StepDecision, StepInput, SwitchReport,
    DEFAULT_SWITCH_WORKERS,
};
use crate::sysproxy;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use crate::monitor::{STATUS_BAD_SECRET, STATUS_CLASH_NOT_RUNNING, STATUS_OPEN_CONTROLLER};

/// 点击「Clash」启动后、等待控制端口期间的过渡状态文字。
pub const STATUS_CLASH_STARTING: &str = "正在启动 Clash Verge…";
/// 当前节点达到失败阈值、候选池测速与切换进行中的状态文字。
pub const STATUS_SWITCHING: &str = "当前节点不可用，正在切换…";
/// 系统代理写注册表失败时的状态行前缀（后接可读原因；下一轮或下次刷新后恢复常态）。
pub const STATUS_PROXY_ERROR_PREFIX: &str = "系统代理设置失败：";
/// 启动 Clash Verge 失败时的状态行前缀。
pub const STATUS_CLASH_START_ERROR_PREFIX: &str = "Clash 启动失败：";
/// 结束 Clash Verge 失败时的状态行前缀。
pub const STATUS_CLASH_STOP_ERROR_PREFIX: &str = "结束 Clash 失败：";

const SLEEP_STEP: Duration = Duration::from_millis(100);
/// 拉起 Clash Verge 后等待控制端口可达的上限。
const START_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
/// 等待控制端口期间的轮询步进。
const START_POLL_STEP: Duration = Duration::from_millis(100);
/// 单次控制端口 TCP 可达性检查的超时。
const PORT_CHECK_TIMEOUT: Duration = Duration::from_millis(200);

/// 工作线程跨轮次的日志去重状态与自动切换状态机（避免每 30s 刷屏）。
#[derive(Debug, Default)]
pub struct WorkerState {
    last_reachable: Option<bool>,
    last_node: Option<String>,
    last_delay_ok: Option<bool>,
    last_error: Option<String>,
    last_system_proxy: Option<bool>,
    last_clash_running: Option<bool>,
    /// 当前选中的非具体节点名（子组 / DIRECT），用于状态行提示；具体节点或无数据为 `None`。
    non_concrete_node: Option<String>,
    /// 上次实际使用的策略组（配置的 `group` 不存在、自动改用别的组时记下来：只打一次日志）。
    last_group: Option<String>,
    /// 自动切换状态机（失败计数、基准节点、候选池耗尽/短暂提示）。
    pub monitor: MonitorState,
}

/// 一轮探测的结果（供测试与后续 #5 复用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundOutcome {
    pub reachable: bool,
    pub node_name: String,
    pub delay_ms: Option<u32>,
    pub error: Option<String>,
}

/// 一轮内部探测结果。
struct Probe {
    node_name: String,
    delay_ms: Option<u32>,
    delay_error: Option<String>,
    /// 当前节点是否为具体节点（子组/DIRECT/空为 false）。
    concrete: bool,
    /// 本轮实际使用的策略组（配置的 group 存在就是它；不存在则自动选中的替代组）。
    group: String,
}

/// 启动后台工作线程。主线程退出前发 `Command::Exit` 并 `join` 该句柄。
pub fn spawn(shared: Arc<AppShared>) -> JoinHandle<()> {
    spawn_with(shared, clash_proc::is_running)
}

/// 可注入「Clash 是否运行」探测的启动入口（单测用，避免依赖本机真实 Clash 状态）。
fn spawn_with<F>(shared: Arc<AppShared>, is_clash_running: F) -> JoinHandle<()>
where
    F: Fn() -> bool + Send + 'static,
{
    thread::Builder::new()
        .name("clash-hud-worker".to_string())
        .spawn(move || worker_loop_with(shared, is_clash_running))
        .expect("启动后台工作线程失败")
}

fn worker_loop_with<F>(shared: Arc<AppShared>, is_clash_running: F)
where
    F: Fn() -> bool,
{
    let mut state = WorkerState::default();
    let mut due = Instant::now();
    let mut pending: Option<Command> = None;

    loop {
        // 处理命令队列：Exit 立即退出；RefreshNow 立即跑一轮；系统代理开关立即写注册表并回写快照；
        // Clash 开关按执行时真实运行态启停（启动时在其中分步等待控制端口，期间仍处理命令）；
        // 自动切换开关按 config 真实值取反、立即持久化并回写快照/状态。
        let mut refresh = false;
        loop {
            let Some(cmd) = pending.take().or_else(|| shared.poll_command()) else {
                break;
            };
            match cmd {
                Command::Exit => {
                    log::info("后台工作线程收到退出命令");
                    return;
                }
                Command::RefreshNow => refresh = true,
                Command::ToggleClash(_desired) => {
                    // 设计说明：与 ToggleSystemProxy 一致，不信 UI 传来的目标布尔值，
                    // 按 worker 执行时的真实运行态决定方向（运行中 → 停止；未运行 → 启动），
                    // 避免快照过时/上次失败后点一下没反应或反向操作。
                    if clash_proc::is_running() {
                        let report = stop_clash(&shared, &mut state);
                        if report.still_running {
                            refresh = true;
                        }
                    } else {
                        let mut exe_path = shared
                            .config
                            .lock()
                            .map(|cfg| cfg.clash_exe_path.clone())
                            .unwrap_or_default();
                        if exe_path.trim().is_empty() {
                            if let Some(found) = crate::autodetect::detect_clash_exe_path() {
                                log::info(&format!("自动探测到 Clash Verge 路径：{found}"));
                                exe_path = found.clone();
                                if let Ok(mut cfg) = shared.config.lock() {
                                    cfg.clash_exe_path = found;
                                }
                            }
                        }
                        if exe_path.trim().is_empty() {
                            let message = format!(
                                "{STATUS_CLASH_START_ERROR_PREFIX}未找到 clash-verge.exe，请在 config.json 填写 clash_exe_path"
                            );
                            log::error(&message);
                            let proxy = sysproxy::is_enabled();
                            shared.update_snapshot(|s| {
                                s.clash_running = clash_proc::is_running();
                                s.system_proxy = proxy;
                                s.status = message.clone();
                            });
                            continue;
                        }
                        let outcome = start_clash_and_wait(&shared, &exe_path, || {
                            shared.poll_command()
                        });
                        match outcome {
                            StartOutcome::Ready => {
                                state.last_clash_running = Some(true);
                                refresh = true;
                            }
                            StartOutcome::Timeout => {
                                state.last_clash_running = Some(clash_proc::is_running());
                            }
                            StartOutcome::Exited => {
                                state.last_clash_running = Some(false);
                                reset_round_state(&mut state);
                            }
                            StartOutcome::Failed(_) => {}
                            StartOutcome::Interrupted(cmd) => {
                                // 启动等待期间收到的新命令：若仍是「启动」方向的重复点击（进程可能
                                // 尚未出现在快照里）则忽略，避免重复拉起；其余命令交回主循环处理。
                                let duplicate_start = matches!(cmd, Command::ToggleClash(_))
                                    && !clash_proc::is_running();
                                if !duplicate_start {
                                    pending = Some(cmd);
                                }
                            }
                        }
                    }
                }
                Command::ToggleAutoSwitch(_desired) => {
                    // 与 ToggleSystemProxy / ToggleClash 一致：不信 UI 传入的目标布尔值，
                    // 按 config 中的真实值取反执行（config 为源，快照由 worker 回写）。
                    let current = shared
                        .config
                        .lock()
                        .map(|cfg| cfg.auto_switch)
                        .unwrap_or(true);
                    let new_value = !current;
                    shared.set_auto_switch(new_value);
                    state.monitor.reset_transient();
                    if let Err(err) = shared.save_config() {
                        log::warn(&format!("保存配置失败（auto_switch={new_value}）: {err}"));
                    }
                    log::info(&format!(
                        "自动切换已{}",
                        if new_value { "开启" } else { "关闭（已暂停）" }
                    ));
                    let snap = shared.snapshot();
                    let status = monitor::resolve_status(&StatusInputs {
                        clash_running: snap.clash_running,
                        port_reachable: snap.port_reachable,
                        pool_exhausted: state.monitor.pool_exhausted(),
                        notice: state.monitor.notice_text(),
                        degraded: state.monitor.degraded(),
                        non_concrete: state.non_concrete_node.as_deref(),
                        auto_switch: new_value,
                    });
                    shared.update_snapshot(|s| {
                        s.auto_switch = new_value;
                        s.status = status;
                    });
                }
                Command::ToggleSystemProxy(_desired) => {
                    // 设计说明：不信 UI 传来的目标布尔值，按执行时注册表真实值取反，
                    // 避免快照过时/失败后 UI 与真实状态不一致时点一下没反应或写到错误方向。
                    let target = !sysproxy::is_enabled();
                    let _ = apply_system_proxy(&shared, target);
                }
            }
        }
        if refresh {
            due = Instant::now();
        }

        if Instant::now() >= due {
            let _ = run_round_with(&shared, &mut state, &is_clash_running);
            let interval_secs = shared
                .config
                .lock()
                .map(|cfg| cfg.interval_seconds)
                .unwrap_or(30)
                .max(1);
            due = Instant::now() + Duration::from_secs(interval_secs as u64);
        }

        // 可中断睡眠：最多 100ms 醒一次处理命令
        let wait = due
            .saturating_duration_since(Instant::now())
            .min(SLEEP_STEP);
        if !wait.is_zero() {
            thread::sleep(wait);
        }
    }
}

/// 写入系统代理并更新快照（#3 开关命令与 #4「关 Clash 前自动关系统代理」共用）。
///
/// - 写入前/失败后都以注册表真实值回写 `Snapshot.system_proxy`；
/// - 失败时写 `Snapshot.status = "系统代理设置失败：<原因>"`、记 ERROR 日志；
/// - 成功时若状态行还停留在上一次失败提示，恢复为按 `port_reachable` 推出的常态文字；
/// - 返回写后重新读取确认的真实状态，失败返回可读原因。
pub fn apply_system_proxy(shared: &AppShared, target: bool) -> Result<bool, String> {
    apply_system_proxy_with(
        shared,
        target,
        sysproxy::write_enabled,
        sysproxy::is_enabled,
        sysproxy::notify_system_changed,
    )
}

/// `apply_system_proxy` 的内部实现；注册表读写与系统通知可注入（单测错误路径用，不碰真实注册表）。
fn apply_system_proxy_with<W, R, N>(
    shared: &AppShared,
    target: bool,
    write: W,
    read_enabled: R,
    notify: N,
) -> Result<bool, String>
where
    W: FnOnce(bool, u16) -> Result<(), String>,
    R: Fn() -> bool,
    N: FnOnce(),
{
    let port = shared
        .config
        .lock()
        .map(|cfg| cfg.proxy_port)
        .unwrap_or(7897);
    match write(target, port) {
        Ok(()) => {
            let actual = read_enabled();
            shared.update_snapshot(|s| {
                s.system_proxy = actual;
                if s.status.starts_with(STATUS_PROXY_ERROR_PREFIX) {
                    s.status = monitor::resolve_status(&StatusInputs {
                        clash_running: s.clash_running,
                        port_reachable: s.port_reachable,
                        pool_exhausted: false,
                        notice: None,
                        degraded: None,
                        non_concrete: None,
                        auto_switch: s.auto_switch,
                    });
                }
            });
            log::info(&format!(
                "系统代理已{}（ProxyServer={}）",
                if actual { "开启" } else { "关闭" },
                sysproxy::proxy_server_for(port)
            ));
            // 先回写 UI 快照，再通知系统刷新（广播可能耗时数百毫秒，不拖慢开关观感）
            notify();
            Ok(actual)
        }
        Err(err) => {
            let actual = read_enabled();
            let message = format!("{STATUS_PROXY_ERROR_PREFIX}{err}");
            log::error(&format!("设置系统代理失败（目标={target}）: {err}"));
            let snap_msg = message.clone();
            shared.update_snapshot(|s| {
                s.system_proxy = actual;
                s.status = snap_msg;
            });
            Err(message)
        }
    }
}

/// 停止 Clash Verge 的结果（供日志/快照更新与单测断言）。
#[derive(Debug, PartialEq, Eq)]
pub struct StopReport {
    /// 停止前系统代理是否开着并被成功关闭。
    pub proxy_turned_off: bool,
    /// 停止前系统代理开着但关闭失败时的可读原因（此时仍继续停止 Clash）。
    pub proxy_error: Option<String>,
    /// `stop_all` 的结果（实际处理过的 PID 列表或错误）。
    pub pids: Result<Vec<u32>, String>,
    /// 停止流程结束后 Clash 是否仍在运行（以真实进程枚举为准）。
    pub still_running: bool,
}

/// 停止 Clash 流程（可注入）：若系统代理开着先关系统代理（复用 #3 实现），再按 PID 结束
/// `clash-verge.exe`，最后按真实状态回写快照。
///
/// 关系统代理失败时仍继续停 Clash（并记 ERROR），避免 Clash 停掉后系统代理仍指向 7897。
fn stop_clash_with<IE, AP, SA, IR, RP>(
    shared: &AppShared,
    state: &mut WorkerState,
    is_proxy_enabled: IE,
    apply_proxy: AP,
    stop_all: SA,
    is_running_after: IR,
    read_system_proxy: RP,
) -> StopReport
where
    IE: FnOnce() -> bool,
    AP: FnOnce(bool) -> Result<bool, String>,
    SA: FnOnce() -> Result<Vec<u32>, String>,
    IR: FnOnce() -> bool,
    RP: FnOnce() -> bool,
{
    let mut proxy_turned_off = false;
    let mut proxy_error = None;
    if is_proxy_enabled() {
        match apply_proxy(false) {
            Ok(_) => proxy_turned_off = true,
            Err(err) => {
                log::error(&format!("关闭系统代理失败，仍继续结束 Clash Verge: {err}"));
                proxy_error = Some(err);
            }
        }
    }

    let pids = stop_all();
    match &pids {
        Ok(list) if list.is_empty() => log::info("Clash Verge 未在运行，无需结束"),
        Ok(list) => log::info(&format!(
            "已结束 Clash Verge（PID {}）",
            clash_proc::format_pids(list)
        )),
        Err(err) => log::error(&format!("结束 Clash Verge 失败: {err}")),
    }

    let still_running = is_running_after();
    let system_proxy = read_system_proxy();
    if still_running {
        // 强制结束失败等：以真实进程状态为准，不把仍在运行的 Clash 标成未运行；
        // worker 会据此立即重跑一轮 probe 修正状态行。
        let stop_error = pids.as_ref().err().cloned();
        shared.update_snapshot(|s| {
            s.clash_running = true;
            s.system_proxy = system_proxy;
            s.status = match &stop_error {
                Some(err) => format!("{STATUS_CLASH_STOP_ERROR_PREFIX}{err}"),
                None => STATUS_OPEN_CONTROLLER.to_string(),
            };
        });
        state.last_clash_running = Some(true);
    } else {
        apply_clash_stopped_snapshot(shared, system_proxy);
        state.last_clash_running = Some(false);
        reset_round_state(state);
    }

    StopReport {
        proxy_turned_off,
        proxy_error,
        pids,
        still_running,
    }
}

fn stop_clash(shared: &AppShared, state: &mut WorkerState) -> StopReport {
    stop_clash_with(
        shared,
        state,
        sysproxy::is_enabled,
        |target| apply_system_proxy(shared, target),
        clash_proc::stop_all,
        clash_proc::is_running,
        sysproxy::is_enabled,
    )
}

/// 把快照写成「Clash 未运行」态（状态优先级最高，自动切换/系统代理由 UI 按 clash_running 置灰）。
fn apply_clash_stopped_snapshot(shared: &AppShared, system_proxy: bool) {
    shared.update_snapshot(|s| {
        s.clash_running = false;
        s.status = STATUS_CLASH_NOT_RUNNING.to_string();
        s.port_reachable = false;
        s.node_name = "--".to_string();
        s.delay_ms = None;
        s.switching = false;
        s.system_proxy = system_proxy;
    });
}

/// 清除跨轮日志去重状态（Clash 启停后重新识别基准，避免误报「已恢复/未变化」）。
fn reset_round_state(state: &mut WorkerState) {
    state.last_reachable = None;
    state.last_node = None;
    state.last_delay_ok = None;
    state.last_error = None;
    state.non_concrete_node = None;
    state.monitor.reset();
}

/// 拉起 Clash Verge 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartOutcome {
    /// 控制端口已可达（worker 随后立刻跑一轮 probe 恢复「监控中」）。
    Ready,
    /// 限定时间内控制端口未可达（已按 probe 提示「请在 Clash Verge 打开外部控制…」）。
    Timeout,
    /// 启动后在等待期间进程退出（回到「Clash 未运行」）。
    Exited,
    /// 启动调用失败（状态行写「Clash 启动失败：…」）。
    Failed(String),
    /// 等待期间收到新命令（交回 worker_loop 继续处理，保证 Exit 等及时响应）。
    Interrupted(Command),
}

fn start_clash_and_wait<PC>(shared: &AppShared, exe_path: &str, poll_cmd: PC) -> StartOutcome
where
    PC: FnMut() -> Option<Command>,
{
    start_clash_and_wait_with(
        shared,
        exe_path,
        clash_proc::start,
        clash_proc::is_running,
        |cfg| controller_port_open(&cfg.controller_url),
        thread::sleep,
        poll_cmd,
        START_WAIT_TIMEOUT,
        START_POLL_STEP,
    )
}

/// 启动 Clash Verge 并分步等待控制端口可达（可注入闭包，单测不碰真实进程/端口）。
///
/// 每次循环都先处理命令（`Exit` 等可及时响应），再检查运行态与控制端口；`sleep` 只睡
/// 剩余时间与步进的较小值，总等待不超过 `timeout`。端口可达后只写 `clash_running=true` 并
/// 返回 `Ready`，由调用方立即跑一轮 probe 恢复正常状态。
#[allow(clippy::too_many_arguments)]
fn start_clash_and_wait_with<ST, IR, PR, SL, PC>(
    shared: &AppShared,
    exe_path: &str,
    start: ST,
    is_running: IR,
    port_ready: PR,
    mut sleep: SL,
    mut poll_cmd: PC,
    timeout: Duration,
    poll_step: Duration,
) -> StartOutcome
where
    ST: FnOnce(&str) -> Result<(), String>,
    IR: Fn() -> bool,
    PR: Fn(&Config) -> bool,
    SL: FnMut(Duration),
    PC: FnMut() -> Option<Command>,
{
    let cfg = shared
        .config
        .lock()
        .map(|cfg| cfg.clone())
        .unwrap_or_default();
    if let Err(err) = start(exe_path) {
        log::error(&format!("启动 Clash Verge 失败: {err}"));
        let running = is_running();
        let proxy = sysproxy::is_enabled();
        let message = format!("{STATUS_CLASH_START_ERROR_PREFIX}{err}");
        shared.update_snapshot(|s| {
            s.clash_running = running;
            s.system_proxy = proxy;
            s.status = message;
        });
        return StartOutcome::Failed(err);
    }

    log::info(&format!(
        "正在启动 Clash Verge（{exe_path}），等待控制端口（最长 {}）",
        describe_wait_timeout(timeout)
    ));
    shared.update_snapshot(|s| s.status = STATUS_CLASH_STARTING.to_string());

    let deadline = Instant::now() + timeout;
    let mut seen_running = false;
    loop {
        if let Some(cmd) = poll_cmd() {
            return StartOutcome::Interrupted(cmd);
        }
        if is_running() {
            if !seen_running {
                seen_running = true;
                // 进程已出现：尽早让 UI 的 Clash 开关显示为开（等待控制端口期间也可点击关闭）
                shared.update_snapshot(|s| s.clash_running = true);
            }
            if port_ready(&cfg) {
                log::info(&format!(
                    "Clash Verge 控制端口已就绪（{}）",
                    cfg.controller_url
                ));
                shared.update_snapshot(|s| s.clash_running = true);
                return StartOutcome::Ready;
            }
        } else if seen_running {
            log::warn("Clash Verge 启动后在等待控制端口期间退出");
            apply_clash_stopped_snapshot(shared, sysproxy::is_enabled());
            return StartOutcome::Exited;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = deadline.saturating_duration_since(now).min(poll_step);
        sleep(wait);
    }

    log::warn(&format!(
        "等待 Clash Verge 控制端口超时（{}）",
        describe_wait_timeout(timeout)
    ));
    let running = is_running();
    let proxy = sysproxy::is_enabled();
    // 走统一优先级：进程已退出/从未出现时仍应为「Clash 未运行」（高于端口不可用）
    let status = monitor::resolve_status(&StatusInputs {
        clash_running: running,
        port_reachable: false,
        pool_exhausted: false,
        notice: None,
        degraded: None,
        non_concrete: None,
        auto_switch: shared.snapshot().auto_switch,
    });
    shared.update_snapshot(|s| {
        s.clash_running = running;
        s.port_reachable = false;
        s.node_name = "--".to_string();
        s.delay_ms = None;
        s.switching = false;
        s.system_proxy = proxy;
        s.status = status;
    });
    StartOutcome::Timeout
}

fn describe_wait_timeout(timeout: Duration) -> String {
    if timeout.as_secs() >= 1 {
        format!("{} 秒", timeout.as_secs())
    } else {
        format!("{} 毫秒", timeout.as_millis())
    }
}

/// 从 `controller_url` 解析 `(host, port)`（与 mihomo 客户端的 `http://` 口径一致）。
fn controller_host_port(base_url: &str) -> Option<(String, u16)> {
    let rest = base_url.trim().strip_prefix("http://")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']')?;
        let host = &after[..end];
        let tail = &after[end + 1..];
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if tail.is_empty() => 80,
            _ => return None,
        };
        Some((host.to_string(), port))
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        Some((host.to_string(), port.parse().ok()?))
    } else if !authority.is_empty() {
        Some((authority.to_string(), 80))
    } else {
        None
    }
}

/// 控制端口 TCP 是否可连（启动后等待阶段用短超时探测，避免被拒绝连接拖住数秒）。
fn controller_port_open(base_url: &str) -> bool {
    let Some((host, port)) = controller_host_port(base_url) else {
        return false;
    };
    let addrs: Vec<SocketAddr> = match (host.as_str(), port).to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(_) => return false,
    };
    addrs
        .iter()
        .any(|addr| TcpStream::connect_timeout(addr, PORT_CHECK_TIMEOUT).is_ok())
}

fn log_clash_running_state(state: &mut WorkerState, clash_running: bool) {
    if state.last_clash_running != Some(clash_running) {
        let text = if clash_running { "运行中" } else { "未运行" };
        if state.last_clash_running.is_some() {
            log::info(&format!("Clash Verge 状态变更: {text}"));
        } else {
            log::info(&format!("Clash Verge 当前状态: {text}"));
        }
        state.last_clash_running = Some(clash_running);
    }
}

fn log_system_proxy_state(state: &mut WorkerState, system_proxy: bool) {
    if state.last_system_proxy != Some(system_proxy) {
        let text = if system_proxy { "开" } else { "关" };
        if state.last_system_proxy.is_some() {
            log::info(&format!("系统代理状态变更: {text}"));
        } else {
            log::info(&format!("系统代理当前状态: {text}"));
        }
        state.last_system_proxy = Some(system_proxy);
    }
}

/// 执行一轮：先判 Clash Verge 是否运行（未运行直接短路）→ 探活 → 读当前节点 → 如为具体节点
/// 则测延迟 → 读系统代理真实状态 → 写快照 + 日志。
///
/// 保留为公开入口供 #5 自动切换逻辑直接调用（正式路径用真实进程枚举；单测走 `run_round_with`）。
#[allow(dead_code)]
pub fn run_round(shared: &AppShared, state: &mut WorkerState) -> RoundOutcome {
    run_round_with(shared, state, clash_proc::is_running)
}

/// `run_round` 的可注入实现（单测不依赖本机 Clash 是否在运行）。
fn run_round_with<F>(shared: &AppShared, state: &mut WorkerState, is_clash_running: F) -> RoundOutcome
where
    F: Fn() -> bool,
{
    let cfg = shared
        .config
        .lock()
        .map(|cfg| cfg.clone())
        .unwrap_or_default();
    let clash_running = is_clash_running();
    log_clash_running_state(state, clash_running);

    if !clash_running {
        // 状态优先级：Clash 未运行 > 外部控制端口不可用。直接短路，不连 9097；
        // 但仍以注册表真实值刷新 system_proxy。
        let system_proxy = sysproxy::is_enabled();
        log_system_proxy_state(state, system_proxy);
        reset_round_state(state);
        shared.update_snapshot(|s| {
            s.clash_running = false;
            s.node_name = "--".to_string();
            s.delay_ms = None;
            s.port_reachable = false;
            s.switching = false;
            s.system_proxy = system_proxy;
            s.auto_switch = cfg.auto_switch;
            s.status = STATUS_CLASH_NOT_RUNNING.to_string();
        });
        return RoundOutcome {
            reachable: false,
            node_name: "--".to_string(),
            delay_ms: None,
            error: None,
        };
    }

    let timeout_ms = cfg.timeout_ms.max(1);
    let client = MihomoClient::new(
        &cfg.controller_url,
        &cfg.secret,
        Duration::from_millis(timeout_ms as u64),
    );

    let probe_result = probe(&client, &cfg);

    // 每轮都以注册表真实值为准：外部（系统设置 / Clash Verge）改了系统代理，下一轮即可反映。
    // 放在探测之后读取，避免探测阻塞期间（连接被拒绝约 2s / 超时）值已变化却写入旧值。
    let system_proxy = sysproxy::is_enabled();
    log_system_proxy_state(state, system_proxy);

    match probe_result {
        Ok(probe) => {
            let reachable = true;
            let Probe {
                mut node_name,
                mut delay_ms,
                delay_error,
                concrete,
                group,
            } = probe;

            // 配置的 group 不存在、自动改用了别的 Selector 组：只记一次日志
            if group != cfg.group && state.last_group.as_deref() != Some(group.as_str()) {
                log::info(&format!(
                    "策略组「{}」不存在，自动改用「{}」",
                    cfg.group, group
                ));
                state.last_group = Some(group.clone());
            }

            // 自动切换状态机：具体节点才参与判定；非具体节点（子组/DIRECT/空）传 None → 跳过。
            // 非具体节点记下名字，供状态行提示「当前为直连（未使用代理）」/「不参与自动切换」。
            state.non_concrete_node = if concrete || node_name == "--" {
                None
            } else {
                Some(node_name.clone())
            };
            let delay_ok = concrete && delay_error.is_none() && delay_ms.is_some();
            let prev_fail = state.monitor.fail_count();
            let prev_baseline = state.monitor.baseline().map(str::to_string);
            let decision = state.monitor.step(&StepInput {
                auto_switch: cfg.auto_switch,
                current: if concrete { Some(node_name.as_str()) } else { None },
                delay_ok,
                fail_threshold: cfg.fail_threshold.max(1),
                fail_window: cfg.fail_window.max(1),
            });

            // 外部手动切换（本轮 now 与上轮基准不同）：以新节点为基准、计数清零（不回切）
            if let (Some(old), Some(new)) = (prev_baseline.as_deref(), state.monitor.baseline()) {
                if old != new {
                    log::info(&format!(
                        "检测到节点已由外部切换：{old} → {new}，以新节点为基准并清零失败计数"
                    ));
                }
            }

            if let (Some(err), _) = (&delay_error, delay_ms) {
                let node_changed = state.last_node.as_deref() != Some(node_name.as_str());
                if node_changed || state.last_delay_ok != Some(false) {
                    log::warn(&format!("节点 {node_name} 延迟测试失败: {err}"));
                }
            }

            let mut switched = false;
            match &decision {
                StepDecision::Healthy => {
                    if prev_fail > 0 {
                        log::info(&format!(
                            "节点 {node_name} 延迟已稳定，最近窗口内失败清零（此前窗口内失败 {prev_fail} 次）"
                        ));
                    }
                }
                StepDecision::Failing { count, threshold } => {
                    if delay_error.is_some() && *count > 1 {
                        log::warn(&format!(
                            "节点 {node_name} 最近 {} 轮内失败 {count}/{threshold} 次（未达切换阈值）",
                            state.monitor.fail_window()
                        ));
                    } else if delay_error.is_none() && state.last_delay_ok == Some(false) {
                        log::info(&format!(
                            "节点 {node_name} 本轮测速成功，但最近窗口内仍有 {count}/{threshold} 次失败，继续观察"
                        ));
                    }
                }
                StepDecision::TriggerSwitch => {
                    log::warn(&format!(
                        "节点 {node_name} 最近 {} 轮内失败达到阈值 {}，开始测候选池并自动切换",
                        state.monitor.fail_window(),
                        cfg.fail_threshold.max(1)
                    ));
                    // 切换期间置 switching=true 并立即把状态行改成「正在切换」（候选测速可能持续数秒到十几秒）；
                    // 候选测速受超时与有界并发约束。
                    shared.update_snapshot(|s| {
                        s.switching = true;
                        s.status = STATUS_SWITCHING.to_string();
                    });
                    let mut switch_cfg = cfg.clone();
                    switch_cfg.group = group.clone();
                    let controller = MihomoController::new(client.clone(), &switch_cfg);
                    let report =
                        monitor::run_switch(&controller, &cfg.regions, DEFAULT_SWITCH_WORKERS);
                    match report {
                        SwitchReport::Switched {
                            from,
                            to,
                            delay_ms: target_delay,
                        } => {
                            state.monitor.on_switched(&to);
                            log::info(&format!(
                                "自动切换成功：{from} → {to}（延迟 {target_delay} ms）"
                            ));
                            node_name = to;
                            delay_ms = Some(target_delay);
                            switched = true;
                        }
                        SwitchReport::NoCandidate { from, considered } => {
                            state.monitor.on_pool_unavailable();
                            log::warn(&format!(
                                "候选池全部不可用（候选 {considered} 个），保持当前节点 {from}，下一轮再试"
                            ));
                        }
                        SwitchReport::SelectFailed { to, error } => {
                            state.monitor.on_switch_failed(&error);
                            log::error(&format!(
                                "自动切换失败：切换到 {to} 时出错（{error}）"
                            ));
                        }
                        SwitchReport::LookupFailed { error } => {
                            state.monitor.on_switch_failed(&error);
                            log::error(&format!("自动切换失败：{error}"));
                        }
                    }
                }
                StepDecision::Skip | StepDecision::Paused => {}
            }

            // 日志去重状态：节点/延迟/连通性（放在切换之后，使本轮快照与日志反映最终节点）
            let recovered = state.last_reachable == Some(false);
            let node_changed = state.last_node.as_deref() != Some(node_name.as_str());
            state.last_reachable = Some(true);
            state.last_error = None;
            if delay_error.is_some() {
                state.last_delay_ok = Some(false);
            } else if concrete && delay_ms.is_some() {
                state.last_delay_ok = Some(true);
            } else {
                state.last_delay_ok = None;
            }
            if recovered {
                log::info(&format!(
                    "控制端口已恢复（{}），当前节点: {}，延迟: {}",
                    cfg.controller_url,
                    node_name,
                    format_delay(delay_ms)
                ));
            } else if node_changed && !switched {
                log::info(&format!(
                    "当前节点: {}，延迟: {}",
                    node_name,
                    format_delay(delay_ms)
                ));
            }
            state.last_node = Some(node_name.clone());

            let status = monitor::resolve_status(&StatusInputs {
                clash_running: true,
                port_reachable: true,
                pool_exhausted: state.monitor.pool_exhausted(),
                notice: state.monitor.notice_text(),
                degraded: state.monitor.degraded(),
                non_concrete: state.non_concrete_node.as_deref(),
                auto_switch: cfg.auto_switch,
            });
            let node_for_snap = node_name.clone();
            shared.update_snapshot(|s| {
                s.clash_running = true;
                s.node_name = node_for_snap;
                s.delay_ms = delay_ms;
                s.port_reachable = reachable;
                s.switching = false;
                s.system_proxy = system_proxy;
                s.auto_switch = cfg.auto_switch;
                s.status = status;
            });

            RoundOutcome {
                reachable,
                node_name,
                delay_ms,
                error: None,
            }
        }
        Err(err) => {
            let error_text = err.to_string();
            let first_failure = state.last_reachable != Some(false);
            if first_failure || state.last_error.as_deref() != Some(error_text.as_str()) {
                log::warn(&format!(
                    "控制端口连接失败（{}）: {}",
                    cfg.controller_url, error_text
                ));
            }
            state.last_reachable = Some(false);
            state.last_error = Some(error_text.clone());
            state.last_node = None;
            state.last_delay_ok = None;
            state.non_concrete_node = None;

            // 401 = secret 不匹配：给出可照做的提示（不是「打开外部控制」）
            let hint = if matches!(err, MihomoError::Unauthorized) {
                STATUS_BAD_SECRET
            } else {
                STATUS_OPEN_CONTROLLER
            };
            shared.update_snapshot(|s| {
                s.clash_running = true;
                s.node_name = "--".to_string();
                s.delay_ms = None;
                s.port_reachable = false;
                s.switching = false;
                s.system_proxy = system_proxy;
                s.auto_switch = cfg.auto_switch;
                s.status = hint.to_string();
            });

            RoundOutcome {
                reachable: false,
                node_name: "--".to_string(),
                delay_ms: None,
                error: Some(error_text),
            }
        }
    }
}

/// 配置的策略组不存在时挑一个替代的 Selector 组：
/// 优先名含「节点选择」→ 名含「选择」→ 恰为 `Proxy` → 名含 `select` → 第一个非 GLOBAL 的 Selector。
/// 没有任何 Selector 组时返回原配置名（后续请求按原错误暴露）。
pub(crate) fn pick_group(
    proxies: &std::collections::HashMap<String, mihomo::ProxyInfo>,
    configured: &str,
) -> String {
    if proxies.contains_key(configured) {
        return configured.to_string();
    }
    let mut selectors: Vec<&str> = proxies
        .iter()
        .filter(|(_, p)| p.kind.eq_ignore_ascii_case("Selector"))
        .map(|(name, _)| name.as_str())
        .collect();
    selectors.sort_unstable();
    if let Some(n) = selectors.iter().find(|n| n.contains("节点选择")) {
        return (*n).to_string();
    }
    if let Some(n) = selectors.iter().find(|n| n.contains("选择")) {
        return (*n).to_string();
    }
    if let Some(n) = selectors.iter().find(|n| n.eq_ignore_ascii_case("Proxy")) {
        return (*n).to_string();
    }
    if let Some(n) = selectors
        .iter()
        .find(|n| n.to_ascii_lowercase().contains("select"))
    {
        return (*n).to_string();
    }
    if let Some(n) = selectors.iter().find(|n| !n.eq_ignore_ascii_case("GLOBAL")) {
        return (*n).to_string();
    }
    configured.to_string()
}

fn probe(client: &MihomoClient, cfg: &Config) -> Result<Probe, MihomoError> {
    // 用 /proxies 的类型表判断「now 是具体节点还是子组/DIRECT」最稳
    let proxies = client.proxies_all()?;
    // 配置的 group 不在 /proxies 里（别人的策略组名未必叫「节点选择」）→ 自动挑一个 Selector 组
    let group_name = pick_group(&proxies, &cfg.group);
    let group = client.group(&group_name)?;
    let now = group.now.trim().to_string();
    if now.is_empty() {
        return Ok(Probe {
            node_name: "--".to_string(),
            delay_ms: None,
            delay_error: None,
            concrete: false,
            group: group_name,
        });
    }

    let kind = proxies.get(&now).map(|p| p.kind.as_str()).unwrap_or("");
    let concrete = proxies.contains_key(&now) && mihomo::is_concrete_node_type(kind);
    if !concrete {
        // 子组（如「自动选择」）或 DIRECT/REJECT：显示原名，延迟 `--`，不报错、不测速
        return Ok(Probe {
            node_name: now,
            delay_ms: None,
            delay_error: None,
            concrete: false,
            group: group_name,
        });
    }

    match client.delay(&now, &cfg.test_url, cfg.timeout_ms.max(1)) {
        Ok(ms) => Ok(Probe {
            node_name: now,
            delay_ms: Some(ms),
            delay_error: None,
            concrete: true,
            group: group_name,
        }),
        // secret 错误按连接失败处理（状态提示 + 下一轮重试，不参与节点失败计数）
        Err(MihomoError::Unauthorized) => Err(MihomoError::Unauthorized),
        // 节点测速失败（超时/非 200/错误 JSON）：延迟显示为 `--`，交给自动切换状态机计数/判定
        Err(err) => Ok(Probe {
            node_name: now,
            delay_ms: None,
            delay_error: Some(err.to_string()),
            concrete: true,
            group: group_name,
        }),
    }
}

fn format_delay(delay_ms: Option<u32>) -> String {
    match delay_ms {
        Some(ms) => format!("{ms} ms"),
        None => "--".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::monitor::STATUS_MONITORING;
    use crate::mihomo::test_support::{MockReply, MockServer};
    use serde_json::json;
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn shared_with(controller_url: &str, timeout_ms: u32) -> Arc<AppShared> {
        let mut cfg = Config::default();
        cfg.controller_url = controller_url.to_string();
        cfg.secret = "test-secret".to_string();
        cfg.timeout_ms = timeout_ms;
        cfg.interval_seconds = 30;
        AppShared::new(cfg, PathBuf::from("unused.json"))
    }

    /// 测试默认按「Clash 在运行」跑一轮（不依赖本机真实 Clash 进程状态）。
    fn run_round_running(shared: &AppShared, state: &mut WorkerState) -> RoundOutcome {
        run_round_with(shared, state, || true)
    }

    fn proxies_json(now: &str, node_kind: Option<&str>) -> serde_json::Value {
        let mut proxies = serde_json::Map::new();
        proxies.insert(
            "节点选择".into(),
            json!({"type": "Selector", "now": now, "all": [now, "自动选择", "DIRECT"]}),
        );
        proxies.insert(
            "自动选择".into(),
            json!({"type": "URLTest", "now": "🇭🇰 香港 01", "all": ["🇭🇰 香港 01"]}),
        );
        if let Some(kind) = node_kind {
            proxies.insert(
                now.into(),
                json!({"type": kind, "alive": true}),
            );
        }
        json!({ "proxies": proxies })
    }

    fn group_json(now: &str) -> serde_json::Value {
        json!({
            "name": "节点选择",
            "type": "Selector",
            "now": now,
            "all": [now, "自动选择", "DIRECT"]
        })
    }

    /// 一个按路径路由的 mock：/proxies → 类型表；/proxies/组名 → now；delay → 延迟
    fn routing_server(
        now: &'static str,
        node_kind: Option<&'static str>,
        delay_reply: MockReply,
    ) -> MockServer {
        let proxies = proxies_json(now, node_kind);
        let group = group_json(now);
        MockServer::start(move |req| {
            if req.target == "/proxies" {
                MockReply::json(200, &proxies.to_string())
            } else if req.target.starts_with("/proxies/") && req.target.contains("/delay?") {
                delay_reply.clone()
            } else if req.target.starts_with("/proxies/") {
                MockReply::json(200, &group.to_string())
            } else {
                MockReply::status(404)
            }
        })
    }

    #[test]
    fn round_shows_concrete_node_and_delay() {
        let server = routing_server(
            "🇭🇰 香港 01 | 倍率 2.0",
            Some("Trojan"),
            MockReply::json(200, r#"{"delay": 72}"#),
        );
        let shared = shared_with(&server.base_url(), 1000);
        let real_system_proxy = sysproxy::is_enabled();
        // auto_switch 在快照里先设成与 config 相反，验证 worker 每轮按 config（源）同步快照；
        // system_proxy 设成与真实注册表值相反，验证 run_round 会用真实值覆盖（只读注册表）；
        // clash_running 设成相反值，验证 run_round 按注入的运行态覆写为 true。
        shared.update_snapshot(|s| {
            s.auto_switch = false;
            s.system_proxy = !real_system_proxy;
            s.clash_running = false;
        });

        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "🇭🇰 香港 01 | 倍率 2.0");
        assert_eq!(outcome.delay_ms, Some(72));
        assert_eq!(outcome.error, None);

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "🇭🇰 香港 01 | 倍率 2.0");
        assert_eq!(snap.delay_ms, Some(72));
        assert!(snap.port_reachable);
        assert_eq!(snap.status, STATUS_MONITORING);
        // auto_switch 与 config 同步（默认开）；system_proxy 以注册表真实值为准；clash_running 反映真实运行态
        assert!(snap.auto_switch);
        assert_eq!(snap.system_proxy, real_system_proxy);
        assert!(snap.clash_running);

        let targets: Vec<String> = server.requests().into_iter().map(|r| r.target).collect();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0], "/proxies");
        assert_eq!(targets[1], "/proxies/%E8%8A%82%E7%82%B9%E9%80%89%E6%8B%A9");
        assert!(targets[2].contains("/delay?url=http%3A%2F%2Fcp.cloudflare.com%2Fgenerate_204&timeout=1000"));
    }

    #[test]
    fn round_child_group_shows_name_without_delay_request() {
        let server = routing_server("自动选择", None, MockReply::json(200, r#"{"delay": 1}"#));
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "自动选择");
        assert_eq!(outcome.delay_ms, None);

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "自动选择");
        assert_eq!(snap.delay_ms, None);
        assert_eq!(snap.status, "当前为「自动选择」，不参与自动切换");
        assert!(snap.port_reachable);
        // 不应发起 delay 请求
        assert!(server.requests().iter().all(|r| !r.target.contains("/delay")));
    }

    #[test]
    fn round_direct_shows_name_without_delay() {
        let server = routing_server("DIRECT", Some("Direct"), MockReply::json(200, r#"{"delay": 1}"#));
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "DIRECT");
        assert_eq!(outcome.delay_ms, None);
        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "DIRECT");
        assert_eq!(snap.delay_ms, None);
        assert_eq!(snap.status, "当前为直连（未使用代理）");
        assert!(server.requests().iter().all(|r| !r.target.contains("/delay")));
    }

    #[test]
    fn round_delay_failure_shows_degraded_status_after_first_failure() {
        let server = routing_server(
            "🇭🇰 香港 01",
            Some("Trojan"),
            MockReply::json(504, r#"{"message":"Timeout"}"#),
        );
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "🇭🇰 香港 01");
        assert_eq!(outcome.delay_ms, None);
        assert!(outcome.error.is_none());

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "🇭🇰 香港 01");
        assert_eq!(snap.delay_ms, None);
        assert_eq!(snap.status, "节点异常（1/2）");
        assert!(snap.port_reachable);
    }

    #[test]
    fn configured_group_missing_falls_back_to_a_selector_group() {
        // 别人配置里策略组不叫「节点选择」：自动改用 /proxies 里的 Selector 组
        let server = MockServer::start(|req| {
            if req.target == "/proxies" {
                MockReply::json(
                    200,
                    r#"{"proxies":{"Proxy":{"type":"Selector","now":"🇸🇬 新加坡 01","all":["🇸🇬 新加坡 01"]},"🇸🇬 新加坡 01":{"type":"Trojan"}}}"#,
                )
            } else if req.target.contains("/delay?") {
                MockReply::json(200, r#"{"delay": 42}"#)
            } else if req.target.contains("Proxy") {
                MockReply::json(
                    200,
                    r#"{"name":"Proxy","type":"Selector","now":"🇸🇬 新加坡 01","all":["🇸🇬 新加坡 01"]}"#,
                )
            } else {
                MockReply::status(404)
            }
        });
        let shared = shared_with(&server.base_url(), 1000); // cfg.group 仍是默认「节点选择」
        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(outcome.reachable, "{:?}", outcome.error);
        assert_eq!(outcome.node_name, "🇸🇬 新加坡 01");
        assert_eq!(outcome.delay_ms, Some(42));
        assert_eq!(state.last_group.as_deref(), Some("Proxy"));
    }

    #[test]
    fn pick_group_prefers_known_names_and_falls_back() {
        use crate::mihomo::ProxyInfo;
        use std::collections::HashMap;
        let sel = |name: &str| ProxyInfo {
            name: name.into(),
            kind: "Selector".into(),
            now: None,
            all: vec![],
        };
        let mut p: HashMap<String, ProxyInfo> = HashMap::new();
        p.insert("GLOBAL".into(), sel("GLOBAL"));
        p.insert("节点选择".into(), sel("节点选择"));
        assert_eq!(pick_group(&p, "不存在"), "节点选择");
        p.remove("节点选择");
        p.insert("Proxy".into(), sel("Proxy"));
        assert_eq!(pick_group(&p, "不存在"), "Proxy");
        p.remove("Proxy");
        p.insert("🚀 代理".into(), sel("🚀 代理"));
        assert_eq!(pick_group(&p, "不存在"), "🚀 代理");
        assert_eq!(pick_group(&p, "🚀 代理"), "🚀 代理");
        let mut none: HashMap<String, ProxyInfo> = HashMap::new();
        none.insert(
            "n".into(),
            ProxyInfo {
                name: "n".into(),
                kind: "Trojan".into(),
                now: None,
                all: vec![],
            },
        );
        assert_eq!(pick_group(&none, "节点选择"), "节点选择");
    }

    #[test]
    fn round_401_shows_bad_secret_hint_not_open_controller() {
        // 401 = secret 不匹配：要提示填 secret，不能误导成「打开外部控制」
        let server = MockServer::start(|_req| MockReply::status(401));
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(!outcome.reachable);
        assert!(outcome.error.is_some());

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
        assert!(!snap.port_reachable);
        assert_eq!(snap.status, STATUS_BAD_SECRET);
        assert_eq!(snap.status, "密钥不匹配：请在配置填 secret");
        assert_ne!(snap.status, STATUS_OPEN_CONTROLLER);
    }

    #[test]
    fn round_connection_refused_shows_open_controller_hint() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let shared = shared_with(&format!("http://{addr}"), 500);
        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(!outcome.reachable);
        let snap = shared.snapshot();
        assert_eq!(snap.status, STATUS_OPEN_CONTROLLER);
        assert!(!snap.port_reachable);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
        // Clash 在运行时外部控制不可用只提示外部控制，不落到「Clash 未运行」
        assert!(snap.clash_running);
    }

    #[test]
    fn round_recovers_after_401() {
        let failing = Arc::new(AtomicBool::new(true));
        let failing_clone = failing.clone();
        let proxies = proxies_json("🇸🇬 新加坡 01", Some("Trojan"));
        let group = group_json("🇸🇬 新加坡 01");
        let server = MockServer::start(move |req| {
            if failing_clone.load(Ordering::Relaxed) {
                return MockReply::status(401);
            }
            if req.target == "/proxies" {
                MockReply::json(200, &proxies.to_string())
            } else if req.target.contains("/delay?") {
                MockReply::json(200, r#"{"delay": 33}"#)
            } else {
                MockReply::json(200, &group.to_string())
            }
        });
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();

        let first = run_round_running(&shared, &mut state);
        assert!(!first.reachable);
        assert_eq!(shared.snapshot().status, STATUS_BAD_SECRET);

        failing.store(false, Ordering::Relaxed);
        let second = run_round_running(&shared, &mut state);
        assert!(second.reachable);
        assert_eq!(second.node_name, "🇸🇬 新加坡 01");
        assert_eq!(second.delay_ms, Some(33));
        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "🇸🇬 新加坡 01");
        assert_eq!(snap.delay_ms, Some(33));
        assert!(snap.port_reachable);
        assert_eq!(snap.status, STATUS_MONITORING);
    }

    #[test]
    fn round_overwrites_ui_clash_placeholder_status() {
        // 模拟旧占位：快照里 status 写成「监控中」等；worker 以真实探测结果覆盖 status
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let shared = shared_with(&format!("http://{addr}"), 500);
        shared.update_snapshot(|s| {
            s.clash_running = true;
            s.status = "监控中".to_string();
        });
        let mut state = WorkerState::default();
        run_round_running(&shared, &mut state);
        let snap = shared.snapshot();
        // 控制端口实际不可达：worker 以真实结果覆盖 status，并写回 clash_running=true
        assert_eq!(snap.status, STATUS_OPEN_CONTROLLER);
        assert!(snap.clash_running);
    }

    #[test]
    fn apply_system_proxy_write_failure_sets_status_without_panic() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        shared.update_snapshot(|s| {
            s.system_proxy = false;
            s.status = STATUS_MONITORING.to_string();
        });

        let result = apply_system_proxy_with(
            &shared,
            true,
            |_target, _port| Err("模拟写入失败".to_string()),
            || false,
            || {},
        );
        assert!(result.is_err());
        let snap = shared.snapshot();
        assert!(!snap.system_proxy);
        assert_eq!(snap.status, "系统代理设置失败：模拟写入失败");

        // 连续失败也不 panic，状态行更新为最新原因
        let result2 = apply_system_proxy_with(
            &shared,
            true,
            |_target, _port| Err("模拟拒绝访问".to_string()),
            || false,
            || {},
        );
        assert!(result2.is_err());
        assert_eq!(shared.snapshot().status, "系统代理设置失败：模拟拒绝访问");
    }

    #[test]
    fn apply_system_proxy_success_updates_snapshot_and_clears_error_status() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        shared.update_snapshot(|s| {
            s.system_proxy = false;
            s.port_reachable = true;
            s.status = format!("{STATUS_PROXY_ERROR_PREFIX}旧错误");
        });

        let mut seen_target = false;
        let mut seen_port = 0u16;
        let result = apply_system_proxy_with(
            &shared,
            true,
            |target, port| {
                seen_target = target;
                seen_port = port;
                Ok(())
            },
            || true,
            || {},
        );
        assert_eq!(result, Ok(true));
        assert!(seen_target);
        assert_eq!(seen_port, 7897);
        let snap = shared.snapshot();
        assert!(snap.system_proxy);
        assert_eq!(snap.status, STATUS_MONITORING);

        // 非错误状态不被成功路径改写
        shared.update_snapshot(|s| s.status = "已切到 香港 01".to_string());
        let result2 = apply_system_proxy_with(
            &shared,
            false,
            |_target, _port| Ok(()),
            || false,
            || {},
        );
        assert_eq!(result2, Ok(false));
        let snap2 = shared.snapshot();
        assert!(!snap2.system_proxy);
        assert_eq!(snap2.status, "已切到 香港 01");
    }

    #[test]
    fn worker_exits_promptly_on_exit_command() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let shared = shared_with(&format!("http://{addr}"), 500);
        let handle = spawn_with(shared.clone(), || true);
        thread::sleep(Duration::from_millis(80));
        assert!(shared.send_command(Command::Exit));

        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = handle.join();
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("工作线程应在 2 秒内响应 Command::Exit 并退出");
    }

    #[test]
    fn refresh_now_triggers_round() {
        let server = routing_server(
            "🇭🇰 香港 01",
            Some("Trojan"),
            MockReply::json(200, r#"{"delay": 55}"#),
        );
        let shared = shared_with(&server.base_url(), 1000);
        let handle = spawn_with(shared.clone(), || true);

        // 首轮立即执行
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && shared.snapshot().delay_ms != Some(55) {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(shared.snapshot().delay_ms, Some(55));
        assert_eq!(shared.snapshot().status, STATUS_MONITORING);

        assert!(shared.send_command(Command::RefreshNow));
        // RefreshNow 后应再产生至少一轮请求
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && server.requests().len() < 6 {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.requests().len() >= 6);

        shared.send_command(Command::Exit);
        let _ = handle.join();
    }

    #[test]
    fn round_not_running_short_circuits_and_skips_probe() {
        // 即使控制端口是活的，只要 Clash 未运行就短路：不发起任何 HTTP 探测
        let server = MockServer::start(|_req| MockReply::json(200, r#"{"delay": 1}"#));
        let shared = shared_with(&server.base_url(), 1000);
        let real_system_proxy = sysproxy::is_enabled();
        shared.update_snapshot(|s| {
            s.clash_running = true;
            s.node_name = "旧节点".to_string();
            s.delay_ms = Some(88);
            s.port_reachable = true;
            s.status = STATUS_MONITORING.to_string();
            s.switching = true;
            s.system_proxy = !real_system_proxy;
        });

        let mut state = WorkerState::default();
        let outcome = run_round_with(&shared, &mut state, || false);
        assert!(!outcome.reachable);
        assert_eq!(outcome.node_name, "--");
        assert_eq!(outcome.delay_ms, None);
        assert!(outcome.error.is_none());

        let snap = shared.snapshot();
        assert!(!snap.clash_running);
        assert_eq!(snap.status, STATUS_CLASH_NOT_RUNNING);
        assert_eq!(snap.status, "Clash 未运行");
        assert!(!snap.port_reachable);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
        assert!(!snap.switching);
        // 未运行态仍刷新系统代理真实值
        assert_eq!(snap.system_proxy, real_system_proxy);
        assert!(server.requests().is_empty());
    }

    #[test]
    fn start_clash_failure_sets_error_status() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let outcome = start_clash_and_wait_with(
            &shared,
            r"D:\nope\clash-verge.exe",
            |_path| Err("找不到 Clash Verge 可执行文件".to_string()),
            || false,
            |_cfg| false,
            |_| {},
            || None,
            Duration::from_millis(50),
            Duration::from_millis(1),
        );
        assert_eq!(
            outcome,
            StartOutcome::Failed("找不到 Clash Verge 可执行文件".to_string())
        );
        let snap = shared.snapshot();
        assert!(!snap.clash_running);
        assert_eq!(snap.status, "Clash 启动失败：找不到 Clash Verge 可执行文件");
        assert!(snap.status.starts_with(STATUS_CLASH_START_ERROR_PREFIX));
    }

    #[test]
    fn start_clash_waits_for_running_and_port_then_probe_recovers_monitoring() {
        let server = routing_server(
            "🇸🇬 新加坡 01",
            Some("Trojan"),
            MockReply::json(200, r#"{"delay": 41}"#),
        );
        let mut cfg = Config::default();
        cfg.controller_url = server.base_url();
        let shared = AppShared::new(cfg, PathBuf::from("unused.json"));

        let started_path = Rc::new(RefCell::new(String::new()));
        let started_path_c = started_path.clone();
        let ready_checks = Rc::new(RefCell::new(0u32));
        let ready_checks_c = ready_checks.clone();
        let outcome = start_clash_and_wait_with(
            &shared,
            r"D:\clash-verge\Clash Verge\clash-verge.exe",
            move |path| {
                *started_path_c.borrow_mut() = path.to_string();
                Ok(())
            },
            || true,
            move |_cfg| {
                let mut count = ready_checks_c.borrow_mut();
                *count += 1;
                *count >= 3
            },
            |_| {},
            || None,
            Duration::from_secs(2),
            Duration::from_millis(1),
        );
        assert_eq!(outcome, StartOutcome::Ready);
        assert_eq!(
            *started_path.borrow(),
            r"D:\clash-verge\Clash Verge\clash-verge.exe"
        );
        assert!(*ready_checks.borrow() >= 3);
        let snap = shared.snapshot();
        assert!(snap.clash_running);
        assert_eq!(snap.status, STATUS_CLASH_STARTING);

        // Ready 后 worker 立即跑一轮 probe：恢复到「监控中」
        let mut state = WorkerState::default();
        let round = run_round_running(&shared, &mut state);
        assert!(round.reachable);
        let snap = shared.snapshot();
        assert!(snap.clash_running);
        assert!(snap.port_reachable);
        assert_eq!(snap.status, STATUS_MONITORING);
        assert_eq!(snap.node_name, "🇸🇬 新加坡 01");
        assert_eq!(snap.delay_ms, Some(41));
    }

    #[test]
    fn start_clash_wait_timeout_sets_open_controller_hint() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let outcome = start_clash_and_wait_with(
            &shared,
            "clash-verge.exe",
            |_path| Ok(()),
            || true,
            |_cfg| false,
            |_| {},
            || None,
            Duration::from_millis(30),
            Duration::from_millis(5),
        );
        assert_eq!(outcome, StartOutcome::Timeout);
        let snap = shared.snapshot();
        assert!(snap.clash_running);
        assert_eq!(snap.status, STATUS_OPEN_CONTROLLER);
        assert!(!snap.port_reachable);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
    }

    #[test]
    fn start_clash_wait_timeout_without_process_reports_clash_not_running() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let outcome = start_clash_and_wait_with(
            &shared,
            "clash-verge.exe",
            |_path| Ok(()),
            || false,
            |_cfg| false,
            |_| {},
            || None,
            Duration::from_millis(30),
            Duration::from_millis(5),
        );
        assert_eq!(outcome, StartOutcome::Timeout);
        let snap = shared.snapshot();
        assert!(!snap.clash_running);
        // 优先级：Clash 未运行 > 外部控制端口不可用
        assert_eq!(snap.status, STATUS_CLASH_NOT_RUNNING);
        assert!(!snap.port_reachable);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
    }

    #[test]
    fn start_clash_exits_during_wait_returns_to_not_running() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let calls = Rc::new(RefCell::new(0u32));
        let calls_c = calls.clone();
        let outcome = start_clash_and_wait_with(
            &shared,
            "clash-verge.exe",
            |_path| Ok(()),
            move || {
                let mut count = calls_c.borrow_mut();
                *count += 1;
                *count == 1
            },
            |_cfg| false,
            |_| {},
            || None,
            Duration::from_secs(2),
            Duration::from_millis(1),
        );
        assert_eq!(outcome, StartOutcome::Exited);
        let snap = shared.snapshot();
        assert!(!snap.clash_running);
        assert_eq!(snap.status, STATUS_CLASH_NOT_RUNNING);
        assert!(!snap.port_reachable);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
    }

    #[test]
    fn start_clash_wait_interrupted_by_command() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let start_called = Rc::new(Cell::new(false));
        let start_called_c = start_called.clone();
        let outcome = start_clash_and_wait_with(
            &shared,
            "clash-verge.exe",
            move |_path| {
                start_called_c.set(true);
                Ok(())
            },
            || false,
            |_cfg| false,
            |_| {},
            || Some(Command::Exit),
            Duration::from_secs(2),
            Duration::from_millis(1),
        );
        assert_eq!(outcome, StartOutcome::Interrupted(Command::Exit));
        assert!(start_called.get());
        assert_eq!(shared.snapshot().status, STATUS_CLASH_STARTING);
    }

    #[test]
    fn stop_flow_turns_proxy_off_before_stopping_clash_and_sets_not_running_state() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        shared.update_snapshot(|s| {
            s.clash_running = true;
            s.node_name = "🇭🇰 香港 01".to_string();
            s.delay_ms = Some(80);
            s.port_reachable = true;
            s.status = STATUS_MONITORING.to_string();
            s.system_proxy = true;
            s.switching = true;
        });
        let events = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let e1 = events.clone();
        let e2 = events.clone();
        let e3 = events.clone();
        let e4 = events.clone();
        let e5 = events.clone();
        let mut state = WorkerState::default();
        let report = stop_clash_with(
            &shared,
            &mut state,
            || {
                e1.borrow_mut().push("check_proxy");
                true
            },
            |target| {
                e2.borrow_mut().push("apply_proxy");
                assert!(!target, "关 Clash 前应关闭系统代理");
                Ok(false)
            },
            || {
                e3.borrow_mut().push("stop_all");
                Ok(vec![4321])
            },
            || {
                e4.borrow_mut().push("is_running_after");
                false
            },
            || {
                e5.borrow_mut().push("read_proxy");
                false
            },
        );
        assert_eq!(
            *events.borrow(),
            vec![
                "check_proxy",
                "apply_proxy",
                "stop_all",
                "is_running_after",
                "read_proxy"
            ]
        );
        assert!(report.proxy_turned_off);
        assert_eq!(report.proxy_error, None);
        assert_eq!(report.pids, Ok(vec![4321]));
        assert!(!report.still_running);

        let snap = shared.snapshot();
        assert!(!snap.clash_running);
        assert_eq!(snap.status, STATUS_CLASH_NOT_RUNNING);
        assert!(!snap.port_reachable);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
        assert!(!snap.switching);
        assert!(!snap.system_proxy);
    }

    #[test]
    fn stop_flow_skips_proxy_when_off_and_continues_when_proxy_close_fails() {
        // 代理本来就关：不调用 apply_proxy，直接停 Clash
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let events = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let e1 = events.clone();
        let e2 = events.clone();
        let e3 = events.clone();
        let e4 = events.clone();
        let mut state = WorkerState::default();
        let report = stop_clash_with(
            &shared,
            &mut state,
            || {
                e1.borrow_mut().push("check_proxy");
                false
            },
            |_target| {
                e2.borrow_mut().push("apply_proxy");
                Ok(false)
            },
            || {
                e3.borrow_mut().push("stop_all");
                Ok(vec![77])
            },
            || {
                e4.borrow_mut().push("is_running_after");
                false
            },
            || false,
        );
        assert_eq!(
            *events.borrow(),
            vec!["check_proxy", "stop_all", "is_running_after"]
        );
        assert!(!report.proxy_turned_off);
        assert_eq!(report.proxy_error, None);
        assert_eq!(report.pids, Ok(vec![77]));

        // 代理开着但关代理失败：仍继续停 Clash，错误记录在 report 中，状态行仍为「Clash 未运行」
        let shared2 = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        let stop_called = Rc::new(Cell::new(false));
        let stop_called_c = stop_called.clone();
        let mut state2 = WorkerState::default();
        let report2 = stop_clash_with(
            &shared2,
            &mut state2,
            || true,
            |_target| Err("系统代理设置失败：模拟拒绝访问".to_string()),
            move || {
                stop_called_c.set(true);
                Ok(vec![88])
            },
            || false,
            || true,
        );
        assert!(stop_called.get());
        assert!(!report2.proxy_turned_off);
        assert_eq!(
            report2.proxy_error.as_deref(),
            Some("系统代理设置失败：模拟拒绝访问")
        );
        assert_eq!(report2.pids, Ok(vec![88]));
        let snap = shared2.snapshot();
        assert!(!snap.clash_running);
        // 状态优先级：Clash 未运行 > 系统代理设置失败提示
        assert_eq!(snap.status, STATUS_CLASH_NOT_RUNNING);
        // 系统代理真实值仍按注册表读取（此处注入为 true，说明关代理失败后仍亮着）
        assert!(snap.system_proxy);
    }

    #[test]
    fn stop_failure_keeps_clash_running_and_sets_error_status() {
        let shared = AppShared::new(Config::default(), PathBuf::from("unused.json"));
        shared.update_snapshot(|s| s.clash_running = true);
        let mut state = WorkerState::default();
        let report = stop_clash_with(
            &shared,
            &mut state,
            || false,
            |_target| Ok(false),
            || Err("强制结束 clash-verge.exe 失败: 拒绝访问".to_string()),
            || true,
            || false,
        );
        assert!(report.still_running);
        assert!(report.pids.is_err());
        let snap = shared.snapshot();
        assert!(snap.clash_running);
        assert_eq!(
            snap.status,
            "结束 Clash 失败：强制结束 clash-verge.exe 失败: 拒绝访问"
        );
        assert!(!snap.system_proxy);
    }

    fn wait_until<F: Fn() -> bool>(cond: F) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        cond()
    }

    struct SwitchState {
        now: String,
        nodes: Vec<(&'static str, &'static str)>,
        delays: std::collections::HashMap<&'static str, Option<u32>>,
        selects: Vec<String>,
        delay_hits: std::collections::HashMap<String, u32>,
    }

    /// 有状态的 mock mihomo：支持 /proxies、组查询、delay、PUT 切换（切换后更新 now）。
    struct SwitchMock {
        server: MockServer,
        state: Arc<std::sync::Mutex<SwitchState>>,
    }

    impl SwitchMock {
        fn start(
            now: &str,
            nodes: &[(&'static str, &'static str)],
            delays: &[(&'static str, Option<u32>)],
        ) -> Self {
            let state = Arc::new(std::sync::Mutex::new(SwitchState {
                now: now.to_string(),
                nodes: nodes.to_vec(),
                delays: delays.iter().cloned().collect(),
                selects: Vec::new(),
                delay_hits: std::collections::HashMap::new(),
            }));
            let st = state.clone();
            let server = MockServer::start(move |req| {
                let group_path = "/proxies/%E8%8A%82%E7%82%B9%E9%80%89%E6%8B%A9";
                if req.method == "PUT" && req.target == group_path {
                    let body: serde_json::Value =
                        serde_json::from_slice(&req.body).unwrap_or(serde_json::Value::Null);
                    let name = body
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let mut g = st.lock().unwrap();
                    g.selects.push(name.clone());
                    g.now = name;
                    return MockReply::status(204);
                }
                if req.target == "/proxies" {
                    let g = st.lock().unwrap();
                    let mut proxies = serde_json::Map::new();
                    for (name, kind) in &g.nodes {
                        proxies.insert((*name).to_string(), json!({"type": kind, "alive": true}));
                    }
                    proxies.insert(
                        "自动选择".to_string(),
                        json!({"type": "URLTest", "now": "", "all": []}),
                    );
                    proxies.insert("DIRECT".to_string(), json!({"type": "Direct"}));
                    proxies.insert(
                        "节点选择".to_string(),
                        json!({"type": "Selector", "now": g.now, "all": group_all(&g.nodes)}),
                    );
                    return MockReply::json(200, &json!({ "proxies": proxies }).to_string());
                }
                if req.target == group_path {
                    let g = st.lock().unwrap();
                    return MockReply::json(
                        200,
                        &json!({
                            "name": "节点选择",
                            "type": "Selector",
                            "now": g.now,
                            "all": group_all(&g.nodes)
                        })
                        .to_string(),
                    );
                }
                if req.target.starts_with("/proxies/") && req.target.contains("/delay?") {
                    let rest = req.target.strip_prefix("/proxies/").unwrap();
                    let encoded = rest.split("/delay?").next().unwrap();
                    let mut g = st.lock().unwrap();
                    let found = g
                        .nodes
                        .iter()
                        .find(|(name, _)| mihomo::percent_encode(name) == encoded)
                        .map(|(name, _)| *name);
                    if let Some(name) = found {
                        *g.delay_hits.entry(name.to_string()).or_insert(0) += 1;
                        let delay = g.delays.get(name).copied().flatten();
                        return match delay {
                            Some(ms) => MockReply::json(200, &json!({"delay": ms}).to_string()),
                            None => MockReply::json(504, r#"{"message":"Timeout"}"#),
                        };
                    }
                    return MockReply::status(404);
                }
                MockReply::status(404)
            });
            Self { server, state }
        }

        fn base_url(&self) -> String {
            self.server.base_url()
        }

        fn current(&self) -> String {
            self.state.lock().unwrap().now.clone()
        }

        fn selects(&self) -> Vec<String> {
            self.state.lock().unwrap().selects.clone()
        }

        fn delay_hits(&self, name: &str) -> u32 {
            *self
                .state
                .lock()
                .unwrap()
                .delay_hits
                .get(name)
                .unwrap_or(&0)
        }

        fn set_delay(&self, name: &'static str, ms: Option<u32>) {
            self.state.lock().unwrap().delays.insert(name, ms);
        }
    }

    fn group_all(nodes: &[(&'static str, &'static str)]) -> Vec<String> {
        let mut all: Vec<String> = nodes.iter().map(|(n, _)| (*n).to_string()).collect();
        all.push("自动选择".to_string());
        all.push("DIRECT".to_string());
        all
    }

    fn shared_with_config(mut mutate: impl FnMut(&mut Config), controller_url: &str) -> Arc<AppShared> {
        let mut cfg = Config::default();
        cfg.controller_url = controller_url.to_string();
        cfg.secret = "test-secret".to_string();
        cfg.timeout_ms = 1000;
        mutate(&mut cfg);
        AppShared::new(cfg, PathBuf::from("unused.json"))
    }

    #[test]
    fn auto_switch_switches_after_two_failures_and_shows_switched_status() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let mock = SwitchMock::start(
            hk,
            &[(hk, "Trojan"), (sg, "Trojan"), (jp, "Trojan")],
            &[(hk, None), (sg, Some(90)), (jp, Some(45))],
        );
        let shared = shared_with_config(|_| {}, &mock.base_url());
        let mut state = WorkerState::default();

        // 第 1 次失败：不切，但状态行立刻显示降级
        let o1 = run_round_running(&shared, &mut state);
        assert!(o1.reachable);
        assert_eq!(o1.node_name, hk);
        assert_eq!(o1.delay_ms, None);
        let snap = shared.snapshot();
        assert_eq!(snap.status, "节点异常（1/2）");
        assert!(snap.auto_switch);
        assert_eq!(state.monitor.fail_count(), 1);
        assert!(mock.selects().is_empty());
        assert_eq!(mock.current(), hk);

        // 第 2 次失败：触发切换，排除当前 HK，选最低延迟 JP（45 < 90）
        let o2 = run_round_running(&shared, &mut state);
        assert!(o2.reachable);
        assert_eq!(o2.node_name, jp);
        assert_eq!(o2.delay_ms, Some(45));
        let snap = shared.snapshot();
        assert_eq!(snap.node_name, jp);
        assert_eq!(snap.delay_ms, Some(45));
        assert_eq!(snap.status, "已切到 🇯🇵 日本 01");
        assert!(!snap.switching);
        assert_eq!(mock.selects(), vec![jp.to_string()]);
        assert_eq!(mock.current(), jp);
        assert_eq!(state.monitor.fail_count(), 0);
        assert_eq!(state.monitor.baseline(), Some(jp));

        // 校验 PUT 请求：Bearer + JSON body
        let put = mock
            .server
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .expect("应发起 PUT 切换请求");
        assert_eq!(put.target, "/proxies/%E8%8A%82%E7%82%B9%E9%80%89%E6%8B%A9");
        assert_eq!(put.header("authorization"), Some("Bearer test-secret"));
        let put_body: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
        assert_eq!(put_body, json!({ "name": jp }));

        // 当前 HK 只做了 2 次监控测速（未进入候选测速）；候选 SG/JP 各测 1 次
        assert_eq!(mock.delay_hits(hk), 2);
        assert_eq!(mock.delay_hits(sg), 1);
        assert_eq!(mock.delay_hits(jp), 1);

        // 第 3 轮：新节点 JP 健康，「已切到 X」短暂保留
        let o3 = run_round_running(&shared, &mut state);
        assert_eq!(o3.node_name, jp);
        assert_eq!(o3.delay_ms, Some(45));
        assert_eq!(shared.snapshot().status, "已切到 🇯🇵 日本 01");
        assert_eq!(mock.selects().len(), 1);

        // 第 4 轮：短暂提示消失，回到「监控中」
        let o4 = run_round_running(&shared, &mut state);
        assert_eq!(o4.node_name, jp);
        assert_eq!(shared.snapshot().status, STATUS_MONITORING);
        assert_eq!(mock.selects().len(), 1, "健康轮不应再发起切换");
    }

    #[test]
    fn auto_switch_pool_exhausted_keeps_node_and_retries_later() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let mock = SwitchMock::start(
            hk,
            &[(hk, "Trojan"), (sg, "Trojan"), (jp, "Trojan")],
            &[(hk, None), (sg, None), (jp, None)],
        );
        let shared = shared_with_config(|_| {}, &mock.base_url());
        let mut state = WorkerState::default();

        let _ = run_round_running(&shared, &mut state);
        assert_eq!(state.monitor.fail_count(), 1);

        // 第 2 次失败触发切换，但候选全挂：不切、保持当前节点、状态提示候选池不可用
        let o2 = run_round_running(&shared, &mut state);
        assert!(o2.reachable);
        assert_eq!(o2.node_name, hk);
        assert_eq!(o2.delay_ms, None);
        let snap = shared.snapshot();
        assert_eq!(snap.node_name, hk);
        assert_eq!(snap.status, monitor::STATUS_POOL_UNAVAILABLE);
        assert!(mock.selects().is_empty());
        assert_eq!(mock.current(), hk);
        assert!(state.monitor.pool_exhausted());
        assert_eq!(state.monitor.fail_count(), 0);

        // 下一轮当前节点仍失败 1 次：状态维持「当前节点不可用，候选池全部不可用」，不切
        let _ = run_round_running(&shared, &mut state);
        assert_eq!(shared.snapshot().status, monitor::STATUS_POOL_UNAVAILABLE);
        assert!(mock.selects().is_empty());
        assert_eq!(mock.current(), hk);

        // 候选池恢复后，下一次达到阈值时重试并切到可用候选
        mock.set_delay(sg, Some(66));
        let o4 = run_round_running(&shared, &mut state);
        assert_eq!(o4.node_name, sg);
        assert_eq!(o4.delay_ms, Some(66));
        let snap = shared.snapshot();
        assert_eq!(snap.node_name, sg);
        assert_eq!(snap.status, "已切到 🇸🇬 新加坡 01");
        assert_eq!(mock.selects(), vec![sg.to_string()]);
        assert_eq!(mock.current(), sg);
        assert!(!state.monitor.pool_exhausted());
    }

    #[test]
    fn auto_switch_off_shows_paused_and_never_switches() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let mock = SwitchMock::start(
            hk,
            &[(hk, "Trojan"), (sg, "Trojan"), (jp, "Trojan")],
            &[(hk, None), (sg, Some(90)), (jp, Some(45))],
        );
        let shared = shared_with_config(|cfg| cfg.auto_switch = false, &mock.base_url());
        let mut state = WorkerState::default();

        for _ in 0..3 {
            let outcome = run_round_running(&shared, &mut state);
            assert!(outcome.reachable);
            assert_eq!(outcome.node_name, hk);
            assert_eq!(outcome.delay_ms, None, "仍应测当前节点延迟用于显示");
            let snap = shared.snapshot();
            assert_eq!(snap.node_name, hk);
            assert!(!snap.auto_switch);
            assert_eq!(snap.status, "已暂停");
            assert_eq!(state.monitor.fail_count(), 0);
        }
        assert!(mock.selects().is_empty(), "关闭自动切换后不应切换");
        assert_eq!(mock.current(), hk);
        // 只测了当前节点，没有测任何候选
        assert_eq!(mock.delay_hits(hk), 3);
        assert_eq!(mock.delay_hits(sg), 0);
        assert_eq!(mock.delay_hits(jp), 0);
    }

    #[test]
    fn auto_switch_off_non_concrete_node_shows_paused_without_delay_request() {
        let server = routing_server("自动选择", None, MockReply::json(200, r#"{"delay": 1}"#));
        let shared = shared_with_config(|cfg| cfg.auto_switch = false, &server.base_url());
        let mut state = WorkerState::default();
        let outcome = run_round_running(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "自动选择");
        assert_eq!(outcome.delay_ms, None);
        let snap = shared.snapshot();
        assert_eq!(snap.status, "已暂停");
        assert!(!snap.auto_switch);
        assert!(server.requests().iter().all(|r| !r.target.contains("/delay")));
    }

    #[test]
    fn toggle_auto_switch_worker_flips_config_persists_and_updates_snapshot() {
        let hk = "🇭🇰 香港 01";
        let server = routing_server(hk, Some("Trojan"), MockReply::json(200, r#"{"delay": 55}"#));
        let dir = std::env::temp_dir().join(format!("clash-hud-toggle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");

        let mut cfg = Config::default();
        cfg.controller_url = server.base_url();
        cfg.secret = "test-secret".to_string();
        cfg.timeout_ms = 1000;
        cfg.interval_seconds = 30;
        cfg.auto_switch = true;
        let shared = AppShared::new(cfg, path.clone());
        // 首次启动默认开启且快照与 config 同步
        assert!(shared.snapshot().auto_switch);
        assert!(shared.config.lock().unwrap().auto_switch);

        let handle = spawn_with(shared.clone(), || true);
        assert!(
            wait_until(|| {
                shared.snapshot().delay_ms == Some(55)
                    && shared.snapshot().status == STATUS_MONITORING
            }),
            "首轮应探测成功并显示监控中"
        );

        // UI 发送目标值 false；worker 按 config 真实值取反并立即持久化
        assert!(shared.send_command(Command::ToggleAutoSwitch(false)));
        assert!(
            wait_until(|| {
                !shared.snapshot().auto_switch && shared.snapshot().status == "已暂停"
            }),
            "关闭后快照应为关且状态显示已暂停"
        );
        assert!(!shared.config.lock().unwrap().auto_switch);
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["auto_switch"], json!(false));
        // 重启后保持：从磁盘重新加载得到 false
        let reloaded = crate::config::load_or_create(&path, crate::config::WindowPos::default());
        assert!(!reloaded.config.auto_switch);

        // 再次点击（UI 传 true）：worker 仍按当前 config 取反回 true 并持久化
        assert!(shared.send_command(Command::ToggleAutoSwitch(true)));
        assert!(
            wait_until(|| {
                shared.snapshot().auto_switch && shared.snapshot().status == STATUS_MONITORING
            }),
            "重新开启后快照应为开且状态回到监控中"
        );
        assert!(shared.config.lock().unwrap().auto_switch);
        let saved2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved2["auto_switch"], json!(true));

        shared.send_command(Command::Exit);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clash_not_running_priority_beats_paused_and_engine_state() {
        let mut cfg = Config::default();
        cfg.auto_switch = false;
        let shared = AppShared::new(cfg, PathBuf::from("unused.json"));
        let mut state = WorkerState::default();
        state.monitor.on_pool_unavailable();
        state.monitor.on_switch_failed("模拟失败");
        let outcome = run_round_with(&shared, &mut state, || false);
        assert!(!outcome.reachable);
        let snap = shared.snapshot();
        assert_eq!(snap.status, STATUS_CLASH_NOT_RUNNING);
        assert!(!snap.auto_switch);
        assert_eq!(state.monitor.fail_count(), 0);
        assert!(!state.monitor.pool_exhausted());
        assert_eq!(state.monitor.notice_text(), None);
    }

    #[test]
    fn controller_host_port_parses_common_forms() {
        assert_eq!(
            controller_host_port("http://127.0.0.1:9097"),
            Some(("127.0.0.1".to_string(), 9097))
        );
        assert_eq!(
            controller_host_port("http://127.0.0.1:9097/"),
            Some(("127.0.0.1".to_string(), 9097))
        );
        assert_eq!(
            controller_host_port(" http://localhost "),
            Some(("localhost".to_string(), 80))
        );
        assert_eq!(
            controller_host_port("http://[::1]:9097"),
            Some(("::1".to_string(), 9097))
        );
        assert_eq!(controller_host_port("https://127.0.0.1:9097"), None);
        assert_eq!(controller_host_port("http://"), None);
    }
}
