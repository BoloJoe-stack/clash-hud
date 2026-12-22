//! 后台工作线程：周期探活 mihomo 控制端口、读取「节点选择」当前节点、测延迟并更新快照；
//! 同时每轮读取 Windows 系统代理注册表真实状态，并执行「系统代理」开关命令（#3）。
//!
//! 每轮只写本 ticket 拥有的字段（`node_name` / `delay_ms` / `port_reachable` / `status` /
//! `switching` / `system_proxy`），不改 `auto_switch` / `clash_running`（分别由 #5/#4 接手）。

use crate::app::{AppShared, Command};
use crate::config::Config;
use crate::log;
use crate::mihomo::{self, MihomoClient, MihomoError};
use crate::sysproxy;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 控制端口可达且读到当前节点时的状态文字。
pub const STATUS_MONITORING: &str = "监控中";
/// 控制端口不可达 / 401 / 超时 / HTTP 错误时的状态提示（下一轮自动重试）。
pub const STATUS_OPEN_CONTROLLER: &str = "请在 Clash Verge 打开外部控制（127.0.0.1:9097）";
/// 系统代理写注册表失败时的状态行前缀（后接可读原因；下一轮或下次刷新后恢复常态）。
pub const STATUS_PROXY_ERROR_PREFIX: &str = "系统代理设置失败：";

const SLEEP_STEP: Duration = Duration::from_millis(100);

/// 工作线程跨轮次的日志去重状态（避免每 30s 刷屏）。
#[derive(Debug, Default)]
pub struct WorkerState {
    last_reachable: Option<bool>,
    last_node: Option<String>,
    last_delay_ok: Option<bool>,
    last_error: Option<String>,
    last_system_proxy: Option<bool>,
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
}

/// 启动后台工作线程。主线程退出前发 `Command::Exit` 并 `join` 该句柄。
pub fn spawn(shared: Arc<AppShared>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("clash-hud-worker".to_string())
        .spawn(move || worker_loop(shared))
        .expect("启动后台工作线程失败")
}

fn worker_loop(shared: Arc<AppShared>) {
    let mut state = WorkerState::default();
    let mut due = Instant::now();

    loop {
        // 处理命令队列：Exit 立即退出；RefreshNow 立即跑一轮；系统代理开关立即写注册表并回写快照；
        // Clash 开关暂按 T2 约定触发一次重跑覆盖 UI 占位（#4 接真实启停）；
        // 自动切换开关由 UI 侧维护 config/快照（#5 接真实逻辑）。
        let mut refresh = false;
        while let Some(cmd) = shared.poll_command() {
            match cmd {
                Command::Exit => {
                    log::info("后台工作线程收到退出命令");
                    return;
                }
                Command::RefreshNow => refresh = true,
                Command::ToggleClash(_) => refresh = true,
                Command::ToggleAutoSwitch(_) => {}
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
            let _ = run_round(&shared, &mut state);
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
                    s.status = if s.port_reachable {
                        STATUS_MONITORING.to_string()
                    } else {
                        STATUS_OPEN_CONTROLLER.to_string()
                    };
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

/// 执行一轮：探活 → 读当前节点 → 如为具体节点则测延迟 → 读系统代理真实状态 → 写快照 + 日志。
pub fn run_round(shared: &AppShared, state: &mut WorkerState) -> RoundOutcome {
    let cfg = shared
        .config
        .lock()
        .map(|cfg| cfg.clone())
        .unwrap_or_default();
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
    if state.last_system_proxy != Some(system_proxy) {
        let text = if system_proxy { "开" } else { "关" };
        if state.last_system_proxy.is_some() {
            log::info(&format!("系统代理状态变更: {text}"));
        } else {
            log::info(&format!("系统代理当前状态: {text}"));
        }
        state.last_system_proxy = Some(system_proxy);
    }

    match probe_result {
        Ok(probe) => {
            let reachable = true;
            let Probe {
                node_name,
                delay_ms,
                delay_error,
            } = probe;

            if state.last_reachable == Some(false) {
                log::info(&format!(
                    "控制端口已恢复（{}），当前节点: {}，延迟: {}",
                    cfg.controller_url,
                    node_name,
                    format_delay(delay_ms)
                ));
            } else if state.last_node.as_deref() != Some(node_name.as_str()) {
                log::info(&format!(
                    "当前节点: {}，延迟: {}",
                    node_name,
                    format_delay(delay_ms)
                ));
            }

            match (&delay_error, delay_ms) {
                (Some(err), _) => {
                    let node_changed = state.last_node.as_deref() != Some(node_name.as_str());
                    if node_changed || state.last_delay_ok != Some(false) {
                        log::warn(&format!("节点 {} 延迟测试失败: {err}", node_name));
                    }
                    state.last_delay_ok = Some(false);
                }
                (None, Some(_)) => state.last_delay_ok = Some(true),
                (None, None) => state.last_delay_ok = None,
            }

            state.last_reachable = Some(true);
            state.last_node = Some(node_name.clone());
            state.last_error = None;

            let node_for_snap = node_name.clone();
            shared.update_snapshot(|s| {
                s.node_name = node_for_snap;
                s.delay_ms = delay_ms;
                s.port_reachable = reachable;
                s.switching = false;
                s.system_proxy = system_proxy;
                s.status = STATUS_MONITORING.to_string();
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

            shared.update_snapshot(|s| {
                s.node_name = "--".to_string();
                s.delay_ms = None;
                s.port_reachable = false;
                s.switching = false;
                s.system_proxy = system_proxy;
                s.status = STATUS_OPEN_CONTROLLER.to_string();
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

fn probe(client: &MihomoClient, cfg: &Config) -> Result<Probe, MihomoError> {
    // 用 /proxies 的类型表判断「now 是具体节点还是子组/DIRECT」最稳
    let proxies = client.proxies_all()?;
    let group = client.group(&cfg.group)?;
    let now = group.now.trim().to_string();
    if now.is_empty() {
        return Ok(Probe {
            node_name: "--".to_string(),
            delay_ms: None,
            delay_error: None,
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
        });
    }

    match client.delay(&now, &cfg.test_url, cfg.timeout_ms.max(1)) {
        Ok(ms) => Ok(Probe {
            node_name: now,
            delay_ms: Some(ms),
            delay_error: None,
        }),
        // secret 错误按连接失败处理（状态提示 + 下一轮重试）
        Err(MihomoError::Unauthorized) => Err(MihomoError::Unauthorized),
        // 节点测速失败（超时/非 200/错误 JSON）：只把延迟显示为 `--`，不判死、不切换（#5 接手）
        Err(err) => Ok(Probe {
            node_name: now,
            delay_ms: None,
            delay_error: Some(err.to_string()),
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
    use crate::mihomo::test_support::{MockReply, MockServer};
    use serde_json::json;
    use std::path::PathBuf;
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
        // auto_switch / clash_running 不归本 ticket 管，设成特定值确认 worker 不会动它们；
        // system_proxy 设成与真实注册表值相反，验证 run_round 会用真实值覆盖（只读注册表）。
        shared.update_snapshot(|s| {
            s.auto_switch = false;
            s.system_proxy = !real_system_proxy;
            s.clash_running = false;
        });

        let mut state = WorkerState::default();
        let outcome = run_round(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "🇭🇰 香港 01 | 倍率 2.0");
        assert_eq!(outcome.delay_ms, Some(72));
        assert_eq!(outcome.error, None);

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "🇭🇰 香港 01 | 倍率 2.0");
        assert_eq!(snap.delay_ms, Some(72));
        assert!(snap.port_reachable);
        assert_eq!(snap.status, STATUS_MONITORING);
        // 不动其他 ticket 的字段；system_proxy 以注册表真实值为准
        assert!(!snap.auto_switch);
        assert_eq!(snap.system_proxy, real_system_proxy);
        assert!(!snap.clash_running);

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
        let outcome = run_round(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "自动选择");
        assert_eq!(outcome.delay_ms, None);

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "自动选择");
        assert_eq!(snap.delay_ms, None);
        assert_eq!(snap.status, STATUS_MONITORING);
        assert!(snap.port_reachable);
        // 不应发起 delay 请求
        assert!(server.requests().iter().all(|r| !r.target.contains("/delay")));
    }

    #[test]
    fn round_direct_shows_name_without_delay() {
        let server = routing_server("DIRECT", Some("Direct"), MockReply::json(200, r#"{"delay": 1}"#));
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();
        let outcome = run_round(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "DIRECT");
        assert_eq!(outcome.delay_ms, None);
        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "DIRECT");
        assert_eq!(snap.delay_ms, None);
        assert_eq!(snap.status, STATUS_MONITORING);
        assert!(server.requests().iter().all(|r| !r.target.contains("/delay")));
    }

    #[test]
    fn round_delay_failure_keeps_node_and_status() {
        let server = routing_server(
            "🇭🇰 香港 01",
            Some("Trojan"),
            MockReply::json(504, r#"{"message":"Timeout"}"#),
        );
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();
        let outcome = run_round(&shared, &mut state);
        assert!(outcome.reachable);
        assert_eq!(outcome.node_name, "🇭🇰 香港 01");
        assert_eq!(outcome.delay_ms, None);
        assert!(outcome.error.is_none());

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "🇭🇰 香港 01");
        assert_eq!(snap.delay_ms, None);
        assert_eq!(snap.status, STATUS_MONITORING);
        assert!(snap.port_reachable);
    }

    #[test]
    fn round_401_shows_open_controller_hint() {
        let server = MockServer::start(|_req| MockReply::status(401));
        let shared = shared_with(&server.base_url(), 1000);
        let mut state = WorkerState::default();
        let outcome = run_round(&shared, &mut state);
        assert!(!outcome.reachable);
        assert!(outcome.error.is_some());

        let snap = shared.snapshot();
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
        assert!(!snap.port_reachable);
        assert_eq!(snap.status, STATUS_OPEN_CONTROLLER);
        assert_eq!(
            snap.status,
            "请在 Clash Verge 打开外部控制（127.0.0.1:9097）"
        );
    }

    #[test]
    fn round_connection_refused_shows_open_controller_hint() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let shared = shared_with(&format!("http://{addr}"), 500);
        let mut state = WorkerState::default();
        let outcome = run_round(&shared, &mut state);
        assert!(!outcome.reachable);
        let snap = shared.snapshot();
        assert_eq!(snap.status, STATUS_OPEN_CONTROLLER);
        assert!(!snap.port_reachable);
        assert_eq!(snap.node_name, "--");
        assert_eq!(snap.delay_ms, None);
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

        let first = run_round(&shared, &mut state);
        assert!(!first.reachable);
        assert_eq!(shared.snapshot().status, STATUS_OPEN_CONTROLLER);

        failing.store(false, Ordering::Relaxed);
        let second = run_round(&shared, &mut state);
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
        // 模拟 T1 UI 点击 Clash 占位：把 status 改成「监控中」或「Clash 未运行」，clash_running 翻转
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let shared = shared_with(&format!("http://{addr}"), 500);
        shared.update_snapshot(|s| {
            s.clash_running = true;
            s.status = "监控中".to_string();
        });
        let mut state = WorkerState::default();
        run_round(&shared, &mut state);
        let snap = shared.snapshot();
        // 控制端口实际不可达：worker 以真实结果覆盖 UI 占位 status，但不动 clash_running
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
        let handle = spawn(shared.clone());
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
        let handle = spawn(shared.clone());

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
}
