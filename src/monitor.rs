//! 自动切换引擎（核心逻辑与 HTTP 解耦）。
//!
//! 组成：
//! - [`Controller`]：引擎访问 Clash 控制面的抽象；生产实现 [`MihomoController`] 包 `MihomoClient` + 配置，
//!   单测注入假控制器；
//! - 候选池过滤：[`candidate_nodes`]（具体节点、排除说明项/内建出口/子组、地区白名单、排除当前节点）；
//! - 状态机：[`MonitorState::step`]（连续失败计数、阈值触发、手动切换重认基准、不回切、关开关不判定）；
//! - 切换流程：[`run_switch`]（并发测候选延迟、选最低、PUT 切换、全挂不切）；
//! - 状态文字与优先级：[`resolve_status`]（Clash 未运行 > 外部控制端口不可用 > 候选池全部不可用 >
//!   短暂提示「已切到 X」/「切换失败：…」> 监控中/已暂停）。

use crate::config::Config;
use crate::mihomo::{self, MihomoClient};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;

/// 控制端口可达、自动切换开启时的状态文字。
pub const STATUS_MONITORING: &str = "监控中";
/// 自动切换关闭（可达）时的状态文字。
pub const STATUS_PAUSED: &str = "已暂停";
/// 触发切换但候选池没有任何可用节点时的状态文字。
pub const STATUS_POOL_UNAVAILABLE: &str = "当前节点不可用，候选池全部不可用";
/// 当前选中 DIRECT（流量未走代理）时的状态文字。
pub const STATUS_DIRECT: &str = "当前为直连（未使用代理）";
/// 当前选中子组等非具体节点时的状态文字前缀（后接节点名）。
pub const STATUS_NON_CONCRETE_PREFIX: &str = "当前为「";
/// 非具体节点状态文字后缀。
pub const STATUS_NON_CONCRETE_SUFFIX: &str = "」，不参与自动切换";
/// 延迟测试出现失败但尚未达到切换阈值时的状态文字前缀（后接 `失败次数/阈值）`）。
pub const STATUS_DEGRADED_PREFIX: &str = "节点异常（";
/// 切换成功后的短暂状态前缀（后接目标节点名）。
pub const STATUS_SWITCHED_PREFIX: &str = "已切到 ";
/// 切换失败（PUT 报错 / 读取候选失败）时的短暂状态前缀。
pub const STATUS_SWITCH_FAILED_PREFIX: &str = "切换失败：";
/// Clash Verge 主程序未运行时的状态文字（最高优先级）。
pub const STATUS_CLASH_NOT_RUNNING: &str = "Clash 未运行";
/// 控制端口不可达 / 超时 / 其它 HTTP 错误时的状态提示（下一轮自动重试）。
pub const STATUS_OPEN_CONTROLLER: &str = "请在 Clash Verge 打开外部控制（127.0.0.1:9097）";
/// secret 不匹配（HTTP 401）时的状态提示（自动探测读不到密钥时让用户知道该填哪一项）。
pub const STATUS_BAD_SECRET: &str = "密钥不匹配：请在配置填 secret";

/// 「已切到 X」等短暂提示保留的轮数（含设置当轮在内共显示约 2 个周期）。
pub const NOTICE_ROUNDS: u8 = 2;
/// 并发测候选池延迟的默认工作线程上限（有界并发）。
pub const DEFAULT_SWITCH_WORKERS: usize = 8;

/// 非具体节点（子组 / DIRECT 等）的状态文字：DIRECT 明确提示未走代理，其余说明不参与自动切换。
pub fn non_concrete_status(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.eq_ignore_ascii_case("DIRECT") {
        STATUS_DIRECT.to_string()
    } else {
        format!("{STATUS_NON_CONCRETE_PREFIX}{trimmed}{STATUS_NON_CONCRETE_SUFFIX}")
    }
}

/// 当前节点已有失败但未达切换阈值时的降级信息（窗口内失败次数 / 阈值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DegradedStatus {
    pub count: u32,
    pub threshold: u32,
}

impl DegradedStatus {
    pub fn text(&self) -> String {
        format!("{STATUS_DEGRADED_PREFIX}{}/{}）", self.count, self.threshold)
    }
}

/// 组内成员（名字 + mihomo `type` 类型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub kind: String,
}

/// 引擎访问 mihomo 控制面的抽象（测试注入假实现，不依赖真实 HTTP）。
pub trait Controller: Sync {
    /// 组当前选中项（`GET /proxies/{group}` 的 `now`）。
    fn current(&self) -> Result<String, String>;
    /// 组内成员及其类型（类型来自 `GET /proxies` 类型表）。
    fn members(&self) -> Result<Vec<Member>, String>;
    /// 测某节点延迟（毫秒）；错误视为该节点不可用。
    fn test_delay(&self, node: &str) -> Result<u32, String>;
    /// 切换组选中项（`PUT /proxies/{group}`）。
    fn select(&self, node: &str) -> Result<(), String>;
}

/// `Controller` 的生产实现：包装 `MihomoClient` 与配置（组名 / 测试 URL / 超时）。
pub struct MihomoController {
    client: MihomoClient,
    group: String,
    test_url: String,
    timeout_ms: u32,
}

impl MihomoController {
    pub fn new(client: MihomoClient, cfg: &Config) -> Self {
        Self {
            client,
            group: cfg.group.clone(),
            test_url: cfg.test_url.clone(),
            timeout_ms: cfg.timeout_ms.max(1),
        }
    }
}

impl Controller for MihomoController {
    fn current(&self) -> Result<String, String> {
        self.client
            .group(&self.group)
            .map(|g| g.now.trim().to_string())
            .map_err(|e| e.to_string())
    }

    fn members(&self) -> Result<Vec<Member>, String> {
        let proxies = self.client.proxies_all().map_err(|e| e.to_string())?;
        let group = self.client.group(&self.group).map_err(|e| e.to_string())?;
        Ok(group
            .all
            .into_iter()
            .map(|name| {
                let kind = proxies
                    .get(&name)
                    .map(|p| p.kind.clone())
                    .unwrap_or_default();
                Member { name, kind }
            })
            .collect())
    }

    fn test_delay(&self, node: &str) -> Result<u32, String> {
        self.client
            .delay(node, &self.test_url, self.timeout_ms)
            .map_err(|e| e.to_string())
    }

    fn select(&self, node: &str) -> Result<(), String> {
        self.client
            .select(&self.group, node)
            .map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------
// 候选池过滤
// ---------------------------------------------------------------------------

struct RegionDef {
    code: &'static str,
    aliases: &'static [&'static str],
}

/// 地区代码 ↔ 国旗 emoji（按代码即时推导）/ 中文地区名映射。
/// 国旗 emoji 由区域指示符 `U+1F1E6 + (字母 - 'A')` 生成，无需逐个硬编码。
const REGION_TABLE: &[RegionDef] = &[
    RegionDef { code: "HK", aliases: &["香港"] },
    RegionDef { code: "SG", aliases: &["新加坡", "狮城"] },
    RegionDef { code: "TW", aliases: &["台湾", "台灣", "台北", "高雄"] },
    RegionDef { code: "JP", aliases: &["日本", "东京", "東京", "大阪"] },
    RegionDef {
        code: "US",
        aliases: &[
            "美国", "美國", "洛杉矶", "洛杉磯", "圣何塞", "西雅图", "纽约", "达拉斯", "芝加哥", "硅谷",
        ],
    },
    RegionDef { code: "KR", aliases: &["韩国", "韓國", "首尔", "首爾"] },
    RegionDef { code: "MO", aliases: &["澳门", "澳門"] },
    RegionDef { code: "GB", aliases: &["英国", "英國", "伦敦", "倫敦"] },
    RegionDef { code: "FR", aliases: &["法国", "法國", "巴黎"] },
    RegionDef { code: "DE", aliases: &["德国", "德國", "法兰克福", "柏林"] },
    RegionDef { code: "IT", aliases: &["意大利", "义大利", "米兰", "罗马"] },
    RegionDef { code: "NO", aliases: &["挪威", "奥斯陆"] },
    RegionDef { code: "CA", aliases: &["加拿大", "多伦多", "温哥华", "溫哥華"] },
    RegionDef { code: "AU", aliases: &["澳大利亚", "澳洲", "悉尼", "墨尔本"] },
    RegionDef { code: "UA", aliases: &["乌克兰", "烏克蘭"] },
    RegionDef { code: "TR", aliases: &["土耳其", "伊斯坦布尔"] },
    RegionDef { code: "AE", aliases: &["阿联酋", "迪拜"] },
    RegionDef { code: "NG", aliases: &["尼日利亚"] },
    RegionDef { code: "PH", aliases: &["菲律宾", "菲律賓", "马尼拉"] },
    RegionDef { code: "TH", aliases: &["泰国", "泰國", "曼谷"] },
    RegionDef { code: "VN", aliases: &["越南"] },
    RegionDef { code: "MY", aliases: &["马来西亚", "馬來西亞", "吉隆坡"] },
    RegionDef { code: "ID", aliases: &["印度尼西亚", "印尼", "雅加达"] },
    RegionDef { code: "IN", aliases: &["印度", "孟买"] },
    RegionDef { code: "AR", aliases: &["阿根廷"] },
    RegionDef { code: "BR", aliases: &["巴西", "圣保罗", "聖保羅"] },
];

/// 由两位地区代码生成国旗 emoji（如 `HK` → 🇭🇰）。
fn flag_emoji(code: &str) -> String {
    let mut out = String::new();
    for b in code.bytes() {
        let b = b.to_ascii_uppercase();
        if b.is_ascii_uppercase() {
            if let Some(ch) = char::from_u32(0x1F1E6 + (b - b'A') as u32) {
                out.push(ch);
            }
        }
    }
    out
}

/// 在（已转大写的）名称中按字母数字边界查找地区代码 token：
/// `HK-01` / `US 01` 命中；`RUSSIA` 不含 `US`；`AUS` 不含 `AU`。
fn contains_code_token(upper_name: &str, code: &str) -> bool {
    if code.is_empty() {
        return false;
    }
    let bytes = upper_name.as_bytes();
    let mut search_from = 0usize;
    while search_from < upper_name.len() {
        let Some(rel) = upper_name[search_from..].find(code) else {
            return false;
        };
        let idx = search_from + rel;
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let end = idx + code.len();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        search_from = end;
    }
    false
}

/// 名称在所有已知地区中文别名中命中的最长者（用于消歧：`印度尼西亚` 不应命中 `印度`）。
fn longest_alias_region(name: &str) -> Option<&'static str> {
    let mut best: Option<(usize, &'static str)> = None;
    for def in REGION_TABLE {
        for alias in def.aliases {
            if name.contains(alias) {
                let len = alias.chars().count();
                if best.map_or(true, |(best_len, _)| len > best_len) {
                    best = Some((len, def.code));
                }
            }
        }
    }
    best.map(|(_, code)| code)
}

/// 名称是否匹配某个地区代码：
/// 1) 国旗 emoji；2) 中文地区名（最长别名消歧）；3) 名称中的代码 token（如 `HK-01`）；
/// 未知代码（不在内置表）只按第 3 条兜底。
pub fn name_matches_region(name: &str, code: &str) -> bool {
    let code = code.trim().to_ascii_uppercase();
    if code.is_empty() {
        return false;
    }
    let upper_name = name.to_ascii_uppercase();
    let known = REGION_TABLE.iter().any(|d| d.code == code);
    if known {
        if name.contains(&flag_emoji(&code)) {
            return true;
        }
        if longest_alias_region(name) == Some(code.as_str()) {
            return true;
        }
    }
    contains_code_token(&upper_name, &code)
}

/// 名称是否匹配配置的地区白名单（任一命中即可；空白名单不命中任何节点）。
pub fn matches_regions(name: &str, regions: &[String]) -> bool {
    regions
        .iter()
        .any(|region| name_matches_region(name, region))
}

/// 名称是否应被排除：说明项（「剩余流量」「套餐到期」）与内建出口名。
pub fn is_excluded_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.contains("剩余流量") || trimmed.contains("套餐到期") {
        return true;
    }
    let upper = trimmed.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE" | "GLOBAL"
    )
}

/// 候选池过滤（纯函数）：具体节点类型、名字不在排除名单、匹配地区白名单、排除当前节点。
pub fn candidate_nodes(members: &[Member], regions: &[String], current: &str) -> Vec<String> {
    let current = current.trim();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for member in members {
        let name = member.name.trim();
        if name.is_empty() || name == current {
            continue;
        }
        if !mihomo::is_concrete_node_type(&member.kind) {
            continue;
        }
        if is_excluded_name(name) {
            continue;
        }
        if !matches_regions(name, regions) {
            continue;
        }
        if seen.insert(member.name.clone()) {
            out.push(member.name.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 状态机
// ---------------------------------------------------------------------------

/// 状态机单轮输入（由调用方从探测结果整理）。
#[derive(Debug, Clone)]
pub struct StepInput<'a> {
    /// 自动切换开关。
    pub auto_switch: bool,
    /// 当前具体节点名；空 / 子组 / DIRECT 等非具体节点传 `None`。
    pub current: Option<&'a str>,
    /// 当前节点本轮延迟测试是否成功。
    pub delay_ok: bool,
    /// 失败阈值（配置值，至少 1）：窗口内失败次数达到该值即触发切换。
    pub fail_threshold: u32,
    /// 失败计数的滑动窗口（最近多少轮，至少 1；小于阈值时按阈值处理）。
    pub fail_window: u32,
}

/// 状态机单轮决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepDecision {
    /// 当前不是具体节点（或为空）：不判定、不切。
    Skip,
    /// 自动切换关闭：不判定、不切。
    Paused,
    /// 本轮测速成功，且最近窗口内没有任何失败。
    Healthy,
    /// 最近窗口内有失败但未达阈值（含本轮成功但窗口内仍有旧失败的情况）。
    Failing { count: u32, threshold: u32 },
    /// 最近窗口内失败次数达到阈值，应进入候选池测速与切换流程。
    TriggerSwitch,
}

/// 自动切换状态机的跨轮状态。
#[derive(Debug, Clone, Default)]
pub struct MonitorState {
    /// 当前监控基准节点（上一轮认到的当前节点；外部手动切换时更新）。
    baseline: Option<String>,
    /// 最近若干轮的结果（true＝失败），长度不超过 `window`。
    recent: VecDeque<bool>,
    /// 最近一次生效的滑动窗口长度。
    window: u32,
    /// 最近一次生效的失败阈值。
    threshold: u32,
    /// 是否处于「候选池全部不可用」状态（恢复/切换成功/关闭开关后清除）。
    pool_exhausted: bool,
    /// 短暂提示文字（「已切到 X」/「切换失败：…」）。
    notice: Option<String>,
    /// 短暂提示剩余轮数。
    notice_rounds_left: u8,
}

impl MonitorState {
    pub fn baseline(&self) -> Option<&str> {
        self.baseline.as_deref()
    }

    /// 最近窗口内的失败次数。
    pub fn fail_count(&self) -> u32 {
        self.recent.iter().filter(|failed| **failed).count() as u32
    }

    /// 最近一次生效的滑动窗口长度。
    pub fn fail_window(&self) -> u32 {
        self.window
    }

    pub fn pool_exhausted(&self) -> bool {
        self.pool_exhausted
    }

    pub fn notice_text(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// 当前降级信息：窗口内有失败但未达阈值时返回 `Some`。
    pub fn degraded(&self) -> Option<DegradedStatus> {
        let count = self.fail_count();
        let threshold = self.threshold.max(1);
        if count > 0 && count < threshold {
            Some(DegradedStatus { count, threshold })
        } else {
            None
        }
    }

    fn clear_history(&mut self) {
        self.recent.clear();
    }

    fn set_notice(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_rounds_left = NOTICE_ROUNDS;
    }

    fn clear_notice(&mut self) {
        self.notice = None;
        self.notice_rounds_left = 0;
    }

    fn tick_notice(&mut self) {
        if self.notice.is_some() {
            if self.notice_rounds_left <= 1 {
                self.clear_notice();
            } else {
                self.notice_rounds_left -= 1;
            }
        }
    }

    /// 切换成功：以新节点为基准，历史清零，显示「已切到 X」短暂提示。
    pub fn on_switched(&mut self, node: &str) {
        self.baseline = Some(node.to_string());
        self.clear_history();
        self.pool_exhausted = false;
        self.set_notice(format!("{STATUS_SWITCHED_PREFIX}{node}"));
    }

    /// 候选池全部不可用：不切换，历史清零，状态置「候选池全部不可用」。
    pub fn on_pool_unavailable(&mut self) {
        self.clear_history();
        self.pool_exhausted = true;
        self.clear_notice();
    }

    /// 切换动作失败（PUT 报错 / 读取候选失败）：显示短暂「切换失败：…」提示。
    pub fn on_switch_failed(&mut self, reason: &str) {
        self.clear_history();
        self.pool_exhausted = false;
        self.set_notice(format!("{STATUS_SWITCH_FAILED_PREFIX}{reason}"));
    }

    /// 清除计数与短暂提示（开关切换后立刻按新状态显示）。
    pub fn reset_transient(&mut self) {
        self.clear_history();
        self.pool_exhausted = false;
        self.clear_notice();
    }

    /// 完全重置（Clash 启停后重新识别基准）。
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 执行一轮状态迁移并给出决策。
    ///
    /// 顺序：短暂提示按轮衰减 → 非具体节点清零跳过 → 基准变化（外部手动切换）重认基准并清零 →
    /// 自动切换关清零暂停 → 记录本轮结果到滑动窗口并判定。
    pub fn step(&mut self, input: &StepInput<'_>) -> StepDecision {
        self.tick_notice();

        let Some(node) = input
            .current
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            self.baseline = None;
            self.clear_history();
            self.pool_exhausted = false;
            self.clear_notice();
            return StepDecision::Skip;
        };

        if self.baseline.as_deref() != Some(node) {
            // 首次或外部手动切换：以当前节点为新基准，清零失败计数与旧提示（不回切）
            self.baseline = Some(node.to_string());
            self.clear_history();
            self.pool_exhausted = false;
            self.clear_notice();
        }

        if !input.auto_switch {
            self.clear_history();
            self.pool_exhausted = false;
            self.clear_notice();
            return StepDecision::Paused;
        }

        let threshold = input.fail_threshold.max(1);
        let window = input.fail_window.max(threshold).max(1) as usize;
        self.window = window as u32;
        self.threshold = threshold;

        self.recent.push_back(!input.delay_ok);
        while self.recent.len() > window {
            self.recent.pop_front();
        }

        let count = self.fail_count();
        if count == 0 {
            self.pool_exhausted = false;
            StepDecision::Healthy
        } else if count >= threshold {
            StepDecision::TriggerSwitch
        } else {
            StepDecision::Failing { count, threshold }
        }
    }
}

// ---------------------------------------------------------------------------
// 切换流程（并发测候选池 + 选最低 + PUT）
// ---------------------------------------------------------------------------

/// 一次切换流程的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchReport {
    /// 切换成功（已 PUT 到延迟最低的候选）。
    Switched {
        from: String,
        to: String,
        delay_ms: u32,
    },
    /// 候选池为空或全部测速失败/不可用，未切换。
    NoCandidate { from: String, considered: usize },
    /// 已选出节点但 PUT 切换失败。
    SelectFailed { to: String, error: String },
    /// 读取当前节点或分组成员失败。
    LookupFailed { error: String },
}

/// 有界并发测试候选延迟：`max_workers` 个工作线程共享候选队列，结果按候选顺序返回。
fn test_candidates(
    controller: &dyn Controller,
    nodes: &[String],
    max_workers: usize,
) -> Vec<(String, Result<u32, String>)> {
    let workers = max_workers.max(1).min(nodes.len());
    if workers == 0 {
        return Vec::new();
    }
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<u32, String>>>> =
        Mutex::new((0..nodes.len()).map(|_| None).collect());

    thread::scope(|scope| {
        let next = &next;
        let results = &results;
        for _ in 0..workers {
            scope.spawn(move || loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= nodes.len() {
                    break;
                }
                let result = controller.test_delay(&nodes[idx]);
                let mut guard = results.lock().unwrap_or_else(|p| p.into_inner());
                guard[idx] = Some(result);
            });
        }
    });

    let guard = results.lock().unwrap_or_else(|p| p.into_inner());
    nodes
        .iter()
        .zip(guard.iter())
        .map(|(node, result)| {
            (
                node.clone(),
                result.clone().unwrap_or_else(|| Err("未完成测试".to_string())),
            )
        })
        .collect()
}

/// 执行一次完整切换流程：
/// 读当前节点与分组成员 → 过滤候选（排除当前）→ 有界并发测延迟 → 选延迟最低的可用节点 → `PUT` 切换。
pub fn run_switch(controller: &dyn Controller, regions: &[String], max_workers: usize) -> SwitchReport {
    let current = match controller.current() {
        Ok(now) => now.trim().to_string(),
        Err(err) => {
            return SwitchReport::LookupFailed {
                error: format!("读取当前节点失败: {err}"),
            }
        }
    };
    let members = match controller.members() {
        Ok(members) => members,
        Err(err) => {
            return SwitchReport::LookupFailed {
                error: format!("读取分组候选失败: {err}"),
            }
        }
    };
    let candidates = candidate_nodes(&members, regions, &current);
    if candidates.is_empty() {
        return SwitchReport::NoCandidate {
            from: current,
            considered: 0,
        };
    }

    let tested = test_candidates(controller, &candidates, max_workers);
    let mut best: Option<(String, u32)> = None;
    for (node, result) in tested {
        if let Ok(delay) = result {
            match &best {
                Some((_, best_delay)) if *best_delay <= delay => {}
                _ => best = Some((node, delay)),
            }
        }
    }
    let Some((target, delay_ms)) = best else {
        return SwitchReport::NoCandidate {
            from: current,
            considered: candidates.len(),
        };
    };

    match controller.select(&target) {
        Ok(()) => SwitchReport::Switched {
            from: current,
            to: target,
            delay_ms,
        },
        Err(error) => SwitchReport::SelectFailed {
            to: target,
            error,
        },
    }
}

// ---------------------------------------------------------------------------
// 状态文字与优先级
// ---------------------------------------------------------------------------

/// 状态优先级输入。
#[derive(Debug, Clone, Copy)]
pub struct StatusInputs<'a> {
    pub clash_running: bool,
    pub port_reachable: bool,
    pub pool_exhausted: bool,
    /// 短暂提示文字（「已切到 X」/「切换失败：…」），由调用方保证只在短暂窗口内传入。
    pub notice: Option<&'a str>,
    /// 当前节点已有失败但未达切换阈值时的降级信息。
    pub degraded: Option<DegradedStatus>,
    /// 当前选中的非具体节点名（子组 / DIRECT）；具体节点或无数据传 `None`。
    pub non_concrete: Option<&'a str>,
    pub auto_switch: bool,
}

/// 状态文字优先级（唯一入口）：
/// Clash 未运行 > 外部控制端口不可用 > 候选池全部不可用 > 短暂提示（已切到 X / 切换失败）>
/// 已暂停（自动切换关闭）> 节点异常（count/threshold）> 非具体节点提示 > 监控中。
pub fn resolve_status(inputs: &StatusInputs<'_>) -> String {
    if !inputs.clash_running {
        return STATUS_CLASH_NOT_RUNNING.to_string();
    }
    if !inputs.port_reachable {
        return STATUS_OPEN_CONTROLLER.to_string();
    }
    if inputs.pool_exhausted {
        return STATUS_POOL_UNAVAILABLE.to_string();
    }
    if let Some(notice) = inputs.notice {
        return notice.to_string();
    }
    if !inputs.auto_switch {
        return STATUS_PAUSED.to_string();
    }
    if let Some(degraded) = inputs.degraded {
        return degraded.text();
    }
    if let Some(name) = inputs.non_concrete {
        return non_concrete_status(name);
    }
    STATUS_MONITORING.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    fn member(name: &str, kind: &str) -> Member {
        Member {
            name: name.to_string(),
            kind: kind.to_string(),
        }
    }

    fn default_regions() -> Vec<String> {
        Config::default().regions
    }

    /// 假控制器：内存里维护当前节点、成员、延迟表、切换记录。
    struct FakeController {
        state: Mutex<FakeState>,
    }

    struct FakeState {
        current: String,
        members: Vec<Member>,
        delays: HashMap<String, Result<u32, String>>,
        current_error: Option<String>,
        members_error: Option<String>,
        select_error: Option<String>,
        selects: Vec<String>,
        tested: Vec<String>,
    }

    impl FakeController {
        fn new(current: &str, members: Vec<Member>) -> Self {
            Self {
                state: Mutex::new(FakeState {
                    current: current.to_string(),
                    members,
                    delays: HashMap::new(),
                    current_error: None,
                    members_error: None,
                    select_error: None,
                    selects: Vec::new(),
                    tested: Vec::new(),
                }),
            }
        }

        fn with_delays(current: &str, members: Vec<Member>, delays: &[(&str, Result<u32, String>)]) -> Self {
            let ctrl = Self::new(current, members);
            {
                let mut st = ctrl.state.lock().unwrap();
                for (name, delay) in delays {
                    st.delays.insert((*name).to_string(), delay.clone());
                }
            }
            ctrl
        }

        fn set_delay(&self, node: &str, result: Result<u32, String>) {
            self.state
                .lock()
                .unwrap()
                .delays
                .insert(node.to_string(), result);
        }

        fn set_current(&self, node: &str) {
            self.state.lock().unwrap().current = node.to_string();
        }

        fn set_current_error(&self, err: Option<&str>) {
            self.state.lock().unwrap().current_error = err.map(str::to_string);
        }

        fn set_members_error(&self, err: Option<&str>) {
            self.state.lock().unwrap().members_error = err.map(str::to_string);
        }

        fn set_select_error(&self, err: Option<&str>) {
            self.state.lock().unwrap().select_error = err.map(str::to_string);
        }

        fn current_node(&self) -> String {
            self.state.lock().unwrap().current.clone()
        }

        fn selects(&self) -> Vec<String> {
            self.state.lock().unwrap().selects.clone()
        }

        fn tested(&self) -> Vec<String> {
            self.state.lock().unwrap().tested.clone()
        }
    }

    impl Controller for FakeController {
        fn current(&self) -> Result<String, String> {
            let st = self.state.lock().unwrap();
            match &st.current_error {
                Some(err) => Err(err.clone()),
                None => Ok(st.current.clone()),
            }
        }

        fn members(&self) -> Result<Vec<Member>, String> {
            let st = self.state.lock().unwrap();
            match &st.members_error {
                Some(err) => Err(err.clone()),
                None => Ok(st.members.clone()),
            }
        }

        fn test_delay(&self, node: &str) -> Result<u32, String> {
            let mut st = self.state.lock().unwrap();
            st.tested.push(node.to_string());
            st.delays
                .get(node)
                .cloned()
                .unwrap_or_else(|| Err("未配置延迟".to_string()))
        }

        fn select(&self, node: &str) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            st.selects.push(node.to_string());
            if let Some(err) = &st.select_error {
                return Err(err.clone());
            }
            st.current = node.to_string();
            Ok(())
        }
    }

    /// 默认滑动窗口：与配置默认值一致（阈值 2、窗口 3）。
    const DEFAULT_WINDOW: u32 = 3;

    /// 模拟 worker 的一轮：测当前节点（若为具体节点）→ step → 必要时 run_switch 并回写状态机。
    fn engine_round(
        controller: &FakeController,
        state: &mut MonitorState,
        auto_switch: bool,
        threshold: u32,
        concrete: bool,
        regions: &[String],
    ) -> (StepDecision, Option<SwitchReport>) {
        engine_round_window(controller, state, auto_switch, threshold, DEFAULT_WINDOW, concrete, regions)
    }

    fn engine_round_window(
        controller: &FakeController,
        state: &mut MonitorState,
        auto_switch: bool,
        threshold: u32,
        window: u32,
        concrete: bool,
        regions: &[String],
    ) -> (StepDecision, Option<SwitchReport>) {
        let current = controller.current().unwrap_or_default();
        let (current_opt, delay_ok) = if concrete && !current.is_empty() {
            (Some(current.as_str()), controller.test_delay(&current).is_ok())
        } else {
            (None, false)
        };
        let decision = state.step(&StepInput {
            auto_switch,
            current: current_opt,
            delay_ok,
            fail_threshold: threshold,
            fail_window: window,
        });
        let switch = if decision == StepDecision::TriggerSwitch {
            let report = run_switch(controller, regions, 4);
            match &report {
                SwitchReport::Switched { to, .. } => state.on_switched(to),
                SwitchReport::NoCandidate { .. } => state.on_pool_unavailable(),
                SwitchReport::SelectFailed { error, .. } | SwitchReport::LookupFailed { error } => {
                    state.on_switch_failed(error)
                }
            }
            Some(report)
        } else {
            None
        };
        (decision, switch)
    }

    fn sample_members() -> Vec<Member> {
        vec![
            member("🇭🇰 香港 01", "Trojan"),
            member("🇸🇬 新加坡 01", "Trojan"),
            member("🇯🇵 日本 01", "Trojan"),
            member("🇹🇼 台湾 01", "Trojan"),
            member("自动选择", "URLTest"),
            member("DIRECT", "Direct"),
            member("剩余流量：100G", "Trojan"),
            member("套餐到期：2027-01-01", "Trojan"),
        ]
    }

    fn ok(delay: u32) -> Result<u32, String> {
        Ok(delay)
    }

    fn err() -> Result<u32, String> {
        Err("HTTP 状态码 504".to_string())
    }

    // ---- 1) 失败 1 次不切 / 2 次切 ----

    #[test]
    fn one_failure_does_not_switch_and_second_failure_switches() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, ok(80)), (jp, ok(40)), (tw, ok(120))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        // 第 1 次失败：计数 1，不切
        let (decision, switch) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(
            decision,
            StepDecision::Failing {
                count: 1,
                threshold: 2
            }
        );
        assert!(switch.is_none());
        assert_eq!(state.fail_count(), 1);
        assert_eq!(state.baseline(), Some(hk));
        assert!(ctrl.selects().is_empty());
        assert_eq!(ctrl.current_node(), hk);

        // 第 2 次失败：触发切换，选延迟最低的 JP（排除当前 HK）
        let (decision, switch) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(decision, StepDecision::TriggerSwitch);
        let report = switch.expect("第 2 次失败应触发切换流程");
        assert_eq!(
            report,
            SwitchReport::Switched {
                from: hk.to_string(),
                to: jp.to_string(),
                delay_ms: 40
            }
        );
        assert_eq!(ctrl.selects(), vec![jp.to_string()]);
        assert_eq!(ctrl.current_node(), jp);
        assert_eq!(state.fail_count(), 0);
        assert_eq!(state.baseline(), Some(jp));
        assert_eq!(state.notice_text(), Some("已切到 🇯🇵 日本 01"));

        let status = resolve_status(&StatusInputs {
            clash_running: true,
            port_reachable: true,
            pool_exhausted: state.pool_exhausted(),
            notice: state.notice_text(),
            degraded: state.degraded(),
            non_concrete: None,
            auto_switch: true,
        });
        assert_eq!(status, "已切到 🇯🇵 日本 01");
    }

    // ---- 2) 滑动窗口：一次成功不清零，旧失败滑出窗口后才恢复 ----

    #[test]
    fn success_keeps_recent_failure_in_window_until_it_slides_out() {
        let hk = "🇭🇰 香港 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[
                (hk, err()),
                ("🇸🇬 新加坡 01", ok(80)),
                ("🇯🇵 日本 01", ok(40)),
                ("🇹🇼 台湾 01", ok(120)),
            ],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        // 第 1 轮失败：窗口内 1 次失败，显示降级但不切换
        let (d1, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d1, StepDecision::Failing { count: 1, threshold: 2 });
        assert_eq!(state.fail_count(), 1);
        assert_eq!(state.degraded(), Some(DegradedStatus { count: 1, threshold: 2 }));

        // 第 2、3 轮成功：旧失败仍在最近 3 轮窗口内 → 仍是 Failing(1)，不切换
        ctrl.set_delay(hk, ok(55));
        let (d2, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d2, StepDecision::Failing { count: 1, threshold: 2 });
        assert_eq!(state.fail_count(), 1);
        assert!(ctrl.selects().is_empty());
        let (d3, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d3, StepDecision::Failing { count: 1, threshold: 2 });

        // 第 4 轮成功：窗口变为 [s, s, s]，失败滑出 → 恢复 Healthy
        let (d4, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d4, StepDecision::Healthy);
        assert_eq!(state.fail_count(), 0);
        assert_eq!(state.degraded(), None);

        // 再次失败 1 次只是计数 1，不应立即切
        ctrl.set_delay(hk, err());
        let (d5, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d5, StepDecision::Failing { count: 1, threshold: 2 });
        assert!(ctrl.selects().is_empty());
        assert_eq!(ctrl.current_node(), hk);
    }

    // ---- 2b) 抖动节点：失败夹着成功也要触发切换（旧「连续 2 次」会永远不切） ----

    #[test]
    fn flapping_fail_success_fail_triggers_switch_within_window() {
        let hk = "🇭🇰 香港 01";
        let jp = "🇯🇵 日本 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), ("🇸🇬 新加坡 01", ok(80)), (jp, ok(40)), ("🇹🇼 台湾 01", ok(120))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        // 第 1 轮失败
        let (d1, sw1) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d1, StepDecision::Failing { count: 1, threshold: 2 });
        assert!(sw1.is_none());

        // 第 2 轮成功（节点抖动恢复）
        ctrl.set_delay(hk, ok(66));
        let (d2, sw2) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d2, StepDecision::Failing { count: 1, threshold: 2 });
        assert!(sw2.is_none());

        // 第 3 轮再失败：最近 3 轮内 2 次失败 → 达到阈值，切走
        ctrl.set_delay(hk, err());
        let (d3, sw3) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d3, StepDecision::TriggerSwitch);
        let Some(SwitchReport::Switched { from, to, .. }) = sw3 else {
            panic!("窗口内 2 次失败应触发切换");
        };
        assert_eq!(from, hk);
        assert_eq!(to, jp);
        assert_eq!(ctrl.selects(), vec![jp.to_string()]);
        assert_eq!(state.fail_count(), 0);
        assert_eq!(state.degraded(), None);
    }

    #[test]
    fn isolated_single_failure_never_triggers_when_window_keeps_it_alone() {
        let hk = "🇭🇰 香港 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, ok(50)), ("🇸🇬 新加坡 01", ok(80)), ("🇯🇵 日本 01", ok(40))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();
        // 每 3 轮才失败 1 次：窗口内永远只有 1 次失败，不触发切换（避免偶发抖动误切）
        for cycle in 0..3 {
            ctrl.set_delay(hk, err());
            let (d, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
            assert_eq!(d, StepDecision::Failing { count: 1, threshold: 2 }, "cycle={cycle}");
            ctrl.set_delay(hk, ok(50));
            for _ in 0..2 {
                let (d, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
                assert!(matches!(d, StepDecision::Failing { .. } | StepDecision::Healthy));
            }
        }
        assert!(ctrl.selects().is_empty());
        assert_eq!(ctrl.current_node(), hk);
    }

    // ---- 3) 选最低延迟且排除当前 ----

    #[test]
    fn switch_picks_lowest_delay_and_excludes_current() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        // 当前 HK 延迟最低（5ms），但必须被排除
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, ok(5)), (sg, ok(80)), (jp, ok(40)), (tw, ok(120))],
        );
        let report = run_switch(&ctrl, &default_regions(), 4);
        assert_eq!(
            report,
            SwitchReport::Switched {
                from: hk.to_string(),
                to: jp.to_string(),
                delay_ms: 40
            }
        );
        assert_eq!(ctrl.selects(), vec![jp.to_string()]);
        let tested = ctrl.tested();
        assert!(!tested.contains(&hk.to_string()), "当前节点不应进入候选测速");
        assert!(tested.contains(&sg.to_string()));
        assert!(tested.contains(&jp.to_string()));
        assert!(tested.contains(&tw.to_string()));
    }

    #[test]
    fn switch_skips_failed_candidates_and_picks_lowest_ok() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, err()), (jp, ok(77)), (tw, ok(133))],
        );
        let report = run_switch(&ctrl, &default_regions(), 4);
        assert_eq!(
            report,
            SwitchReport::Switched {
                from: hk.to_string(),
                to: jp.to_string(),
                delay_ms: 77
            }
        );
    }

    // ---- 4) 全挂不切 + 下一轮重试 ----

    #[test]
    fn all_candidates_unavailable_keeps_current_and_retries_next_cycle() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, err()), (jp, err()), (tw, err())],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        let _ = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        let (decision, switch) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(decision, StepDecision::TriggerSwitch);
        let report = switch.expect("应触发切换流程");
        assert!(matches!(
            report,
            SwitchReport::NoCandidate { considered: 3, .. }
        ));
        assert!(ctrl.selects().is_empty());
        assert_eq!(ctrl.current_node(), hk);
        assert_eq!(state.fail_count(), 0);
        assert!(state.pool_exhausted());
        let status = resolve_status(&StatusInputs {
            clash_running: true,
            port_reachable: true,
            pool_exhausted: state.pool_exhausted(),
            notice: state.notice_text(),
            degraded: state.degraded(),
            non_concrete: None,
            auto_switch: true,
        });
        assert_eq!(status, STATUS_POOL_UNAVAILABLE);

        // 下一轮当前节点仍失败 1 次：状态维持「候选池全部不可用」，不切
        let (d_next, sw_next) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(
            d_next,
            StepDecision::Failing {
                count: 1,
                threshold: 2
            }
        );
        assert!(sw_next.is_none());
        assert!(ctrl.selects().is_empty());
        assert!(state.pool_exhausted());

        // 候选池恢复后，下一周期再次达阈值时重试并切走
        ctrl.set_delay(sg, ok(66));
        let (_d, sw) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        let Some(SwitchReport::Switched { to, .. }) = sw else {
            panic!("应在下一周期重试并切到可用候选");
        };
        assert_eq!(to, sg);
        assert!(!state.pool_exhausted());
        assert_eq!(state.fail_count(), 0);
    }

    #[test]
    fn empty_candidate_pool_does_not_switch() {
        let hk = "🇭🇰 香港 01";
        let members = vec![member(hk, "Trojan"), member("🇬🇧 英国 01", "Trojan")];
        let ctrl = FakeController::with_delays(hk, members, &[(hk, err()), ("🇬🇧 英国 01", ok(20))]);
        let report = run_switch(&ctrl, &default_regions(), 4);
        assert!(matches!(report, SwitchReport::NoCandidate { considered: 0, .. }));
        assert!(ctrl.selects().is_empty());
        assert!(ctrl.tested().is_empty());
    }

    // ---- 5) 不回切 ----

    #[test]
    fn does_not_switch_back_when_old_node_recovers() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, ok(80)), (jp, ok(40)), (tw, ok(120))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        let _ = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        let (_d, sw) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert!(matches!(sw, Some(SwitchReport::Switched { .. })));
        assert_eq!(ctrl.current_node(), jp);
        assert_eq!(ctrl.selects(), vec![jp.to_string()]);

        // 旧节点 HK 恢复且延迟更低
        ctrl.set_delay(hk, ok(10));
        for _ in 0..4 {
            let (decision, sw) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
            assert_eq!(decision, StepDecision::Healthy);
            assert!(sw.is_none());
        }
        assert_eq!(ctrl.current_node(), jp, "旧节点恢复后不应自动切回");
        assert_eq!(ctrl.selects(), vec![jp.to_string()], "健康轮不应再发起切换");
        assert_eq!(state.baseline(), Some(jp));
        assert_eq!(state.fail_count(), 0);
    }

    // ---- 6) 手动切换重认基准 ----

    #[test]
    fn manual_switch_resets_baseline_and_fail_count() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, err()), (jp, ok(40)), (tw, ok(120))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        // HK 失败 1 次：计数 1
        let (d1, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d1, StepDecision::Failing { count: 1, threshold: 2 });
        assert_eq!(state.baseline(), Some(hk));

        // 外部手动切到 SG（SG 也失败）：以 SG 为新基准、旧计数清零，只累计到 1，不切
        ctrl.set_current(sg);
        let (d2, sw2) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d2, StepDecision::Failing { count: 1, threshold: 2 });
        assert!(sw2.is_none());
        assert_eq!(state.baseline(), Some(sg));
        assert_eq!(state.fail_count(), 1);
        assert!(ctrl.selects().is_empty());

        // 再失败 1 次才触发切换；排除当前 SG，选 JP
        let (_d3, sw3) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        let Some(SwitchReport::Switched { from, to, .. }) = sw3 else {
            panic!("SG 连续失败 2 次应触发切换");
        };
        assert_eq!(from, sg);
        assert_eq!(to, jp);
        assert_eq!(ctrl.selects(), vec![jp.to_string()]);
    }

    #[test]
    fn manual_switch_clears_previous_notice() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, ok(80)), (jp, ok(40)), (tw, ok(120))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();
        let _ = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        let _ = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(state.notice_text(), Some("已切到 🇯🇵 日本 01"));

        // 外部手动切到 SG（健康）：旧提示清除，基准变为 SG
        ctrl.set_current(sg);
        ctrl.set_delay(sg, ok(33));
        let (decision, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(decision, StepDecision::Healthy);
        assert_eq!(state.notice_text(), None);
        assert_eq!(state.baseline(), Some(sg));
        assert_eq!(state.fail_count(), 0);
    }

    // ---- 7) 关开关只测不切 ----

    #[test]
    fn auto_switch_off_measures_but_never_switches() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, ok(80)), (jp, ok(40)), (tw, ok(120))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        for _ in 0..5 {
            let (decision, switch) = engine_round(&ctrl, &mut state, false, 2, true, &regions);
            assert_eq!(decision, StepDecision::Paused);
            assert!(switch.is_none());
            assert_eq!(state.fail_count(), 0);
            assert!(state.pool_exhausted() == false);
        }
        // 仍显示测速结果（当前节点被测试过），但从不测候选、从不切换
        let tested = ctrl.tested();
        assert_eq!(tested.len(), 5);
        assert!(tested.iter().all(|n| n == hk));
        assert!(ctrl.selects().is_empty());
        assert_eq!(ctrl.current_node(), hk);

        let status = resolve_status(&StatusInputs {
            clash_running: true,
            port_reachable: true,
            pool_exhausted: state.pool_exhausted(),
            notice: state.notice_text(),
            degraded: state.degraded(),
            non_concrete: None,
            auto_switch: false,
        });
        assert_eq!(status, STATUS_PAUSED);
        assert_eq!(status, "已暂停");

        // 重新开启后恢复判定：连续 2 次失败即切换
        let (d1, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d1, StepDecision::Failing { count: 1, threshold: 2 });
        let (_d2, sw) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert!(matches!(sw, Some(SwitchReport::Switched { .. })));
    }

    #[test]
    fn auto_switch_off_clears_pool_exhausted_and_notice_status() {
        let hk = "🇭🇰 香港 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[("🇸🇬 新加坡 01", err()), ("🇯🇵 日本 01", err()), ("🇹🇼 台湾 01", err())],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();
        state.on_pool_unavailable();
        assert!(state.pool_exhausted());
        let (decision, _) = engine_round(&ctrl, &mut state, false, 2, true, &regions);
        assert_eq!(decision, StepDecision::Paused);
        assert!(!state.pool_exhausted());
        assert_eq!(state.notice_text(), None);

        // 短暂「切换失败」提示在关闭自动切换后同样被清除
        state.on_switch_failed("模拟失败");
        assert!(state.notice_text().is_some());
        let (decision2, _) = engine_round(&ctrl, &mut state, false, 2, true, &regions);
        assert_eq!(decision2, StepDecision::Paused);
        assert_eq!(state.notice_text(), None);
    }

    // ---- 8) 非具体节点跳过 ----

    #[test]
    fn non_concrete_current_node_skips_decision() {
        let ctrl = FakeController::with_delays(
            "自动选择",
            sample_members(),
            &[("🇸🇬 新加坡 01", ok(80)), ("🇯🇵 日本 01", ok(40))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();

        for _ in 0..5 {
            let (decision, switch) = engine_round(&ctrl, &mut state, true, 2, false, &regions);
            assert_eq!(decision, StepDecision::Skip);
            assert!(switch.is_none());
            assert_eq!(state.fail_count(), 0);
            assert_eq!(state.baseline(), None);
        }
        assert!(ctrl.selects().is_empty());
        assert!(ctrl.tested().is_empty(), "非具体节点不应测速也不应测候选");

        // 空节点（now 为空）同样跳过
        ctrl.set_current("");
        let (decision, _) = engine_round(&ctrl, &mut state, true, 2, false, &regions);
        assert_eq!(decision, StepDecision::Skip);
        assert_eq!(state.fail_count(), 0);
    }

    #[test]
    fn non_concrete_node_clears_previous_fail_count_and_pool_state() {
        let hk = "🇭🇰 香港 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), ("🇸🇬 新加坡 01", ok(80)), ("🇯🇵 日本 01", ok(40))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();
        let _ = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(state.fail_count(), 1);
        state.on_pool_unavailable();

        // 当前变为非具体节点：清零且不切
        let decision = state.step(&StepInput {
            auto_switch: true,
            current: None,
            delay_ok: false,
            fail_threshold: 2,
            fail_window: 3,
        });
        assert_eq!(decision, StepDecision::Skip);
        assert_eq!(state.fail_count(), 0);
        assert!(!state.pool_exhausted());
        assert_eq!(state.baseline(), None);
    }

    // ---- 9) 过滤规则 ----

    #[test]
    fn candidate_filter_excludes_notes_groups_builtins_and_non_whitelisted_regions() {
        let members = vec![
            member("剩余流量：100G", "Trojan"),
            member("套餐到期：2027-01-01", "Trojan"),
            member("🇭🇰 香港 剩余流量 50G", "Trojan"),
            member("DIRECT", "Direct"),
            member("DIRECT", "Trojan"),
            member("REJECT", "Reject"),
            member("PASS", "Pass"),
            member("自动选择", "URLTest"),
            member("故障转移", "Fallback"),
            member("🇭🇰 香港 01", "Trojan"),
            member("홍콩? no", "Trojan"),
            member("香港 IPLC 02", "Shadowsocks"),
            member("🇸🇬 新加坡 01", "Vless"),
            member("台湾 01", "Trojan"),
            member("日本 01", "Trojan"),
            member("美国 01", "Trojan"),
            member("韩国 01", "Trojan"),
            member("🇬🇧 英国 01", "Trojan"),
            member("🇩🇪 德国 01", "Trojan"),
            member("🇲🇴 澳门 01", "Trojan"),
            member("🇺🇸 美国 02", "Trojan"),
        ];
        let regions = default_regions();
        let got = candidate_nodes(&members, &regions, "");
        assert_eq!(
            got,
            vec![
                "🇭🇰 香港 01".to_string(),
                "香港 IPLC 02".to_string(),
                "🇸🇬 新加坡 01".to_string(),
                "台湾 01".to_string(),
                "日本 01".to_string(),
                "美国 01".to_string(),
                "韩国 01".to_string(),
                "🇺🇸 美国 02".to_string(),
            ]
        );
    }

    #[test]
    fn candidate_filter_region_codes_chinese_aliases_and_disambiguation() {
        let members = vec![
            member("🇭🇰 香港 01", "Trojan"),
            member("🇸🇬 新加坡 01", "Trojan"),
            member("🇹🇼 台湾 01", "Trojan"),
            member("🇯🇵 日本 01", "Trojan"),
            member("🇺🇸 美国 01", "Trojan"),
            member("🇰🇷 韩国 01", "Trojan"),
            member("🇲🇴 澳门 01", "Trojan"),
            member("🇬🇧 英国 01", "Trojan"),
            member("🇩🇪 德国 01", "Trojan"),
            member("🇫🇷 法国 01", "Trojan"),
            member("🇮🇹 意大利 01", "Trojan"),
            member("🇳🇴 挪威 01", "Trojan"),
            member("🇨🇦 加拿大 01", "Trojan"),
            member("🇦🇺 澳大利亚 01", "Trojan"),
            member("🇺🇦 乌克兰 01", "Trojan"),
            member("🇹🇷 土耳其 01", "Trojan"),
            member("🇦🇪 阿联酋 01", "Trojan"),
            member("🇳🇬 尼日利亚 01", "Trojan"),
            member("🇵🇭 菲律宾 01", "Trojan"),
            member("🇹🇭 泰国 01", "Trojan"),
            member("🇻🇳 越南 01", "Trojan"),
            member("🇲🇾 马来西亚 01", "Trojan"),
            member("🇮🇳 印度 01", "Trojan"),
            member("🇮🇩 印度尼西亚 01", "Trojan"),
            member("🇦🇷 阿根廷 01", "Trojan"),
            member("🇧🇷 巴西 01", "Trojan"),
        ];

        // 默认 6 地区
        let got = candidate_nodes(&members, &default_regions(), "");
        assert_eq!(
            got,
            vec![
                "🇭🇰 香港 01".to_string(),
                "🇸🇬 新加坡 01".to_string(),
                "🇹🇼 台湾 01".to_string(),
                "🇯🇵 日本 01".to_string(),
                "🇺🇸 美国 01".to_string(),
                "🇰🇷 韩国 01".to_string(),
            ]
        );

        // 改配置：仅 GB/DE
        let gb_de = vec!["GB".to_string(), "DE".to_string()];
        assert_eq!(
            candidate_nodes(&members, &gb_de, ""),
            vec!["🇬🇧 英国 01".to_string(), "🇩🇪 德国 01".to_string()]
        );

        // 小写/带空格也能生效
        let lower = vec![" hk ".to_string(), "jp".to_string()];
        assert_eq!(
            candidate_nodes(&members, &lower, ""),
            vec!["🇭🇰 香港 01".to_string(), "🇯🇵 日本 01".to_string()]
        );

        // 印度 vs 印度尼西亚消歧：IN 不应命中印度尼西亚
        let in_only = vec!["IN".to_string()];
        let in_names: Vec<&str> = members
            .iter()
            .filter(|m| name_matches_region(&m.name, "IN"))
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(in_names, vec!["🇮🇳 印度 01"]);
        assert!(!candidate_nodes(&members, &in_only, "").contains(&"🇮🇩 印度尼西亚 01".to_string()));
        assert!(candidate_nodes(&members, &in_only, "").contains(&"🇮🇳 印度 01".to_string()));

        // 全量支持代码：每个都能通过国旗命中
        for def in REGION_TABLE {
            let name = format!("{} node", flag_emoji(def.code));
            assert!(
                name_matches_region(&name, def.code),
                "国旗应匹配 {}",
                def.code
            );
        }
    }

    #[test]
    fn candidate_filter_unknown_code_fallback_and_token_boundaries() {
        let members = vec![
            member("NL-01", "Trojan"),
            member("NL 02", "Trojan"),
            member("US-01", "Trojan"),
            member("RUSSIA 01", "Trojan"),
            member("AUS 01", "Trojan"),
            member("hk01", "Trojan"),
            member("香港 01", "Trojan"),
        ];
        // 未知地区代码 NL：按名称包含 NL（边界）兜底
        let nl = vec!["NL".to_string()];
        assert_eq!(
            candidate_nodes(&members, &nl, ""),
            vec!["NL-01".to_string(), "NL 02".to_string()]
        );

        // US 不应误命中 RUSSIA / AUS / hk01；hk01 无分隔符也不误命中 HK
        let us = vec!["US".to_string()];
        assert_eq!(candidate_nodes(&members, &us, ""), vec!["US-01".to_string()]);

        let hk = vec!["HK".to_string()];
        assert_eq!(candidate_nodes(&members, &hk, ""), vec!["香港 01".to_string()]);
    }

    #[test]
    fn candidate_filter_excludes_current_node_and_handles_empty_regions() {
        let members = vec![
            member("🇭🇰 香港 01", "Trojan"),
            member("🇭🇰 香港 02", "Trojan"),
            member("🇸🇬 新加坡 01", "Trojan"),
        ];
        assert_eq!(
            candidate_nodes(&members, &default_regions(), "🇭🇰 香港 01"),
            vec!["🇭🇰 香港 02".to_string(), "🇸🇬 新加坡 01".to_string()]
        );
        assert!(
            candidate_nodes(&members, &[], "").is_empty(),
            "空地区白名单不命中任何节点"
        );
    }

    #[test]
    fn region_config_change_takes_effect() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let uk = "🇬🇧 英国 01";
        let members = vec![
            member(hk, "Trojan"),
            member(sg, "Trojan"),
            member(uk, "Trojan"),
        ];
        let ctrl = FakeController::with_delays(hk, members, &[(sg, ok(80)), (uk, ok(20))]);

        // 默认白名单：阈值触发后切到 SG（UK 不在白名单）
        let mut state = MonitorState::default();
        let _ = engine_round(&ctrl, &mut state, true, 2, true, &default_regions());
        let Some(SwitchReport::Switched { to, .. }) =
            engine_round(&ctrl, &mut state, true, 2, true, &default_regions()).1
        else {
            panic!("默认地区白名单下应切到 SG");
        };
        assert_eq!(to, sg);

        // 改配置地区为 GB：以当前 SG 为基准，再触发切换时只考虑 GB（UK）
        ctrl.set_current(sg);
        ctrl.set_delay(sg, err());
        let gb = vec!["GB".to_string()];
        let _ = engine_round(&ctrl, &mut state, true, 2, true, &gb);
        let Some(SwitchReport::Switched { from, to, .. }) =
            engine_round(&ctrl, &mut state, true, 2, true, &gb).1
        else {
            panic!("改地区配置后应切到 UK");
        };
        assert_eq!(from, sg);
        assert_eq!(to, uk);
    }

    // ---- 状态优先级 ----

    #[test]
    fn status_priority_follows_spec_order() {
        let base = StatusInputs {
            clash_running: true,
            port_reachable: true,
            pool_exhausted: false,
            notice: Some("已切到 X"),
            degraded: None,
            non_concrete: None,
            auto_switch: true,
        };
        // Clash 未运行压过一切
        assert_eq!(
            resolve_status(&StatusInputs {
                clash_running: false,
                port_reachable: false,
                pool_exhausted: true,
                notice: Some("已切到 X"),
                degraded: None,
                non_concrete: None,
                auto_switch: false,
            }),
            STATUS_CLASH_NOT_RUNNING
        );
        // 外部控制端口不可用压过候选池/提示
        assert_eq!(
            resolve_status(&StatusInputs {
                clash_running: true,
                port_reachable: false,
                pool_exhausted: true,
                notice: Some("已切到 X"),
                degraded: None,
                non_concrete: None,
                auto_switch: true,
            }),
            STATUS_OPEN_CONTROLLER
        );
        // 候选池全部不可用压过已切到 X
        assert_eq!(
            resolve_status(&StatusInputs {
                pool_exhausted: true,
                ..base
            }),
            STATUS_POOL_UNAVAILABLE
        );
        // 短暂提示压过监控中/已暂停，也压过降级/非具体节点
        assert_eq!(resolve_status(&base), "已切到 X");
        assert_eq!(
            resolve_status(&StatusInputs {
                notice: Some("切换失败：HTTP 状态码 500"),
                auto_switch: false,
                ..base
            }),
            "切换失败：HTTP 状态码 500"
        );
        assert_eq!(
            resolve_status(&StatusInputs {
                degraded: Some(DegradedStatus {
                    count: 1,
                    threshold: 2
                }),
                ..base
            }),
            "已切到 X"
        );
        // 降级（节点异常）压过非具体节点与监控中；自动切换暂停时显示已暂停
        let degraded = DegradedStatus {
            count: 1,
            threshold: 2,
        };
        assert_eq!(
            resolve_status(&StatusInputs {
                notice: None,
                degraded: Some(degraded),
                non_concrete: Some("自动选择"),
                ..base
            }),
            "节点异常（1/2）"
        );
        assert_eq!(
            resolve_status(&StatusInputs {
                notice: None,
                degraded: Some(degraded),
                auto_switch: false,
                ..base
            }),
            STATUS_PAUSED
        );
        // 非具体节点提示：DIRECT 明确提示未走代理，子组说明不参与自动切换
        assert_eq!(
            resolve_status(&StatusInputs {
                notice: None,
                non_concrete: Some("DIRECT"),
                ..base
            }),
            "当前为直连（未使用代理）"
        );
        assert_eq!(
            resolve_status(&StatusInputs {
                notice: None,
                non_concrete: Some("自动选择"),
                ..base
            }),
            "当前为「自动选择」，不参与自动切换"
        );
        // 常态：监控中 / 已暂停
        assert_eq!(
            resolve_status(&StatusInputs {
                notice: None,
                ..base
            }),
            STATUS_MONITORING
        );
        assert_eq!(
            resolve_status(&StatusInputs {
                notice: None,
                auto_switch: false,
                ..base
            }),
            STATUS_PAUSED
        );
    }

    // ---- 短暂提示时长 ----

    #[test]
    fn switched_notice_is_short_lived_over_two_rounds() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, ok(80)), (jp, ok(40)), (tw, ok(120))],
        );
        let mut state = MonitorState::default();
        let regions = default_regions();
        let _ = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        let (_d, sw) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert!(matches!(sw, Some(SwitchReport::Switched { .. })));
        assert_eq!(state.notice_text(), Some("已切到 🇯🇵 日本 01"));

        // 下一轮（新节点健康）：仍显示「已切到 X」
        let (d1, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d1, StepDecision::Healthy);
        assert_eq!(state.notice_text(), Some("已切到 🇯🇵 日本 01"));

        // 再下一轮：提示消失，回到监控中
        let (d2, _) = engine_round(&ctrl, &mut state, true, 2, true, &regions);
        assert_eq!(d2, StepDecision::Healthy);
        assert_eq!(state.notice_text(), None);
        let status = resolve_status(&StatusInputs {
            clash_running: true,
            port_reachable: true,
            pool_exhausted: state.pool_exhausted(),
            notice: state.notice_text(),
            degraded: state.degraded(),
            non_concrete: None,
            auto_switch: true,
        });
        assert_eq!(status, STATUS_MONITORING);
    }

    // ---- 切换失败 / 读取失败 ----

    #[test]
    fn select_failure_reports_notice_and_does_not_panic() {
        let hk = "🇭🇰 香港 01";
        let sg = "🇸🇬 新加坡 01";
        let jp = "🇯🇵 日本 01";
        let tw = "🇹🇼 台湾 01";
        let ctrl = FakeController::with_delays(
            hk,
            sample_members(),
            &[(hk, err()), (sg, ok(80)), (jp, ok(40)), (tw, ok(120))],
        );
        ctrl.set_select_error(Some("HTTP 状态码 500"));
        let report = run_switch(&ctrl, &default_regions(), 4);
        assert_eq!(
            report,
            SwitchReport::SelectFailed {
                to: jp.to_string(),
                error: "HTTP 状态码 500".to_string()
            }
        );
        assert_eq!(ctrl.current_node(), hk, "PUT 失败后当前节点不变");

        let mut state = MonitorState::default();
        state.on_switch_failed("HTTP 状态码 500");
        assert_eq!(state.fail_count(), 0);
        let status = resolve_status(&StatusInputs {
            clash_running: true,
            port_reachable: true,
            pool_exhausted: state.pool_exhausted(),
            notice: state.notice_text(),
            degraded: state.degraded(),
            non_concrete: None,
            auto_switch: true,
        });
        assert_eq!(status, "切换失败：HTTP 状态码 500");
    }

    #[test]
    fn lookup_failures_are_reported() {
        let hk = "🇭🇰 香港 01";
        let ctrl = FakeController::new(hk, sample_members());
        ctrl.set_current_error(Some("连接失败"));
        let report = run_switch(&ctrl, &default_regions(), 4);
        assert!(matches!(report, SwitchReport::LookupFailed { .. }));
        if let SwitchReport::LookupFailed { error } = report {
            assert!(error.contains("读取当前节点失败"));
            assert!(error.contains("连接失败"));
        }

        let ctrl2 = FakeController::new(hk, sample_members());
        ctrl2.set_members_error(Some("HTTP 状态码 401"));
        let report2 = run_switch(&ctrl2, &default_regions(), 4);
        assert!(matches!(report2, SwitchReport::LookupFailed { .. }));
    }

    // ---- 有界并发 ----

    struct SlowController {
        candidates: Vec<String>,
        sleep: Duration,
        gate: Mutex<Gate>,
        cv: Condvar,
        active_max: AtomicUsize,
        tested: AtomicUsize,
        selects: Mutex<Vec<String>>,
    }

    struct Gate {
        active: usize,
        max: usize,
    }

    impl SlowController {
        fn new(count: usize, sleep_ms: u64) -> Self {
            Self {
                candidates: (0..count).map(|i| format!("🇭🇰 香港 {i:02}")).collect(),
                sleep: Duration::from_millis(sleep_ms),
                gate: Mutex::new(Gate { active: 0, max: 0 }),
                cv: Condvar::new(),
                active_max: AtomicUsize::new(0),
                tested: AtomicUsize::new(0),
                selects: Mutex::new(Vec::new()),
            }
        }
    }

    impl Controller for SlowController {
        fn current(&self) -> Result<String, String> {
            Ok("🇸🇬 新加坡 01".to_string())
        }
        fn members(&self) -> Result<Vec<Member>, String> {
            Ok(self
                .candidates
                .iter()
                .map(|n| member(n, "Trojan"))
                .collect())
        }
        fn test_delay(&self, node: &str) -> Result<u32, String> {
            {
                let mut gate = self.gate.lock().unwrap();
                gate.active += 1;
                if gate.active > gate.max {
                    gate.max = gate.active;
                }
                if gate.active > self.active_max.load(Ordering::Relaxed) {
                    self.active_max.store(gate.active, Ordering::Relaxed);
                }
                self.cv.notify_all();
                if gate.active < 2 {
                    // 等待第二个并发工作线程到来（最多 80ms），用于确认确有并发
                    let _ = self.cv.wait_timeout(gate, Duration::from_millis(80)).unwrap();
                }
            }
            thread::sleep(self.sleep);
            {
                let mut gate = self.gate.lock().unwrap();
                gate.active -= 1;
            }
            self.tested.fetch_add(1, Ordering::Relaxed);
            // 让索引靠后的节点延迟更低，验证仍按最低延迟选
            let idx: u32 = node
                .rsplit(' ')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            Ok(1000u32.saturating_sub(idx * 10))
        }
        fn select(&self, node: &str) -> Result<(), String> {
            self.selects.lock().unwrap().push(node.to_string());
            Ok(())
        }
    }

    #[test]
    fn switch_tests_candidates_with_bounded_concurrency() {
        let ctrl = SlowController::new(12, 5);
        let report = run_switch(&ctrl, &default_regions(), 4);
        let tested = ctrl.tested.load(Ordering::Relaxed);
        let max_active = ctrl.active_max.load(Ordering::Relaxed);
        assert_eq!(tested, 12, "所有候选都应被测到");
        assert!(max_active <= 4, "并发数不得超过工作线程上限，实际 {max_active}");
        assert!(max_active >= 2, "应确实并发测速，实际最大并发 {max_active}");
        match report {
            SwitchReport::Switched { to, delay_ms, .. } => {
                assert_eq!(to, "🇭🇰 香港 11");
                assert_eq!(delay_ms, 890);
            }
            other => panic!("应选到最低延迟候选，实际 {other:?}"),
        }
        assert_eq!(
            ctrl.selects.lock().unwrap().as_slice(),
            &["🇭🇰 香港 11".to_string()]
        );
    }

    #[test]
    fn switch_workers_cap_below_candidate_count() {
        for workers in [1usize, 2, 3] {
            let ctrl = SlowController::new(8, 2);
            let report = run_switch(&ctrl, &default_regions(), workers);
            let max_active = ctrl.active_max.load(Ordering::Relaxed);
            assert!(
                max_active <= workers,
                "workers={workers} 时并发 {max_active} 超上限"
            );
            assert!(matches!(report, SwitchReport::Switched { .. }));
            assert_eq!(ctrl.tested.load(Ordering::Relaxed), 8);
        }
    }

    #[test]
    fn flag_emoji_maps_codes() {
        assert_eq!(flag_emoji("HK"), "🇭🇰");
        assert_eq!(flag_emoji("us"), "🇺🇸");
        assert_eq!(flag_emoji("JP"), "🇯🇵");
        assert_eq!(flag_emoji("GB"), "🇬🇧");
    }
}
