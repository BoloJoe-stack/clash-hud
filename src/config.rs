//! 配置读写：`%APPDATA%\clash-hud\config.json`。
//!
//! 规则：
//! - 文件缺失 / 字段缺失 / 字段类型不对 → 用 SPEC 默认值，并把补全后的完整配置写回；
//! - 未知字段原样保留（存进 `extra`，写回时一并写出）；
//! - 坏 JSON → 备份为 `config.json.bad`，用默认值重建 `config.json`；
//! - 写出的 JSON 为带缩进的格式化文本。

use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DATA_DIR_NAME: &str = "clash-hud";
pub const CONFIG_FILE_NAME: &str = "config.json";

/// 已知字段清单：不在其中的键视为「未知字段」原样保留。
pub const KNOWN_KEYS: [&str; 13] = [
    "controller_url",
    "secret",
    "group",
    "interval_seconds",
    "timeout_ms",
    "fail_threshold",
    "fail_window",
    "test_url",
    "regions",
    "proxy_port",
    "clash_exe_path",
    "auto_switch",
    "window_pos",
];

/// 窗口位置（物理像素，屏幕坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowPos {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub controller_url: String,
    pub secret: String,
    pub group: String,
    pub interval_seconds: u32,
    pub timeout_ms: u32,
    pub fail_threshold: u32,
    /// 失败计数的滑动窗口（最近多少轮）：窗口内失败次数达到 `fail_threshold` 即切换。
    /// 小于 `fail_threshold` 时按 `fail_threshold` 处理（退化为连续失败）。
    pub fail_window: u32,
    pub test_url: String,
    pub regions: Vec<String>,
    pub proxy_port: u16,
    pub clash_exe_path: String,
    pub auto_switch: bool,
    pub window_pos: WindowPos,
    /// 未知字段（保留原值，写回时原样输出）。
    pub extra: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            controller_url: "http://127.0.0.1:9097".to_string(),
            secret: "set-your-secret".to_string(),
            group: "节点选择".to_string(),
            interval_seconds: 30,
            timeout_ms: 5000,
            fail_threshold: 2,
            fail_window: 3,
            test_url: "http://cp.cloudflare.com/generate_204".to_string(),
            regions: vec![
                "HK".to_string(),
                "SG".to_string(),
                "TW".to_string(),
                "JP".to_string(),
                "US".to_string(),
                "KR".to_string(),
            ],
            proxy_port: 7897,
            clash_exe_path: r"D:\clash-verge\Clash Verge\clash-verge.exe".to_string(),
            auto_switch: true,
            window_pos: WindowPos::default(),
            extra: Map::new(),
        }
    }
}

/// `%APPDATA%\clash-hud`（取不到 APPDATA 时退回临时目录下的同名子目录）。
pub fn data_dir() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(appdata) if !appdata.is_empty() => PathBuf::from(appdata).join(DATA_DIR_NAME),
        _ => std::env::temp_dir().join(DATA_DIR_NAME),
    }
}

/// 首次启动的默认窗口位置：工作区右上角，留出边距。
pub fn default_window_pos(work_right: i32, work_top: i32, window_width_px: i32, margin_px: i32) -> WindowPos {
    WindowPos {
        x: work_right - window_width_px - margin_px,
        y: work_top + margin_px,
    }
}

/// 加载配置；必要时补全并写回。返回的 `warnings` 由调用方写入日志。
pub struct LoadOutcome {
    pub config: Config,
    pub warnings: Vec<String>,
    pub wrote_file: bool,
    pub bad_backup: Option<PathBuf>,
}

/// 读取 `path`，缺失的字段用默认值补全并写回；`fallback_pos` 用于文件不存在或 `window_pos` 缺失/非法时。
pub fn load_or_create(path: &Path, fallback_pos: WindowPos) -> LoadOutcome {
    let mut warnings: Vec<String> = Vec::new();
    let mut obj = Map::new();
    let mut needs_write = false;
    let mut bad_backup = None;

    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => obj = map,
            Ok(_) => {
                warnings.push(format!("配置文件 {} 顶层不是 JSON 对象，已备份并使用默认值", path.display()));
                bad_backup = Some(back_up_bad(path, &mut warnings));
                needs_write = true;
            }
            Err(err) => {
                warnings.push(format!("配置文件 {} 不是合法 JSON（{err}），已备份并使用默认值", path.display()));
                bad_backup = Some(back_up_bad(path, &mut warnings));
                needs_write = true;
            }
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            needs_write = true;
        }
        Err(err) => {
            warnings.push(format!("读取配置文件 {} 失败（{err}），本次使用默认值", path.display()));
            needs_write = true;
        }
    }

    let (config, changed) = merge_object(&obj, fallback_pos, &mut warnings);
    if changed {
        needs_write = true;
    }

    let mut wrote_file = false;
    if needs_write {
        match save(path, &config) {
            Ok(()) => wrote_file = true,
            Err(err) => warnings.push(format!("写入配置文件 {} 失败（{err}）", path.display())),
        }
    }

    LoadOutcome {
        config,
        warnings,
        wrote_file,
        bad_backup,
    }
}

/// 原子写出（先写临时文件再改名，失败则直接覆盖写）。
pub fn save(path: &Path, config: &Config) -> io::Result<()> {
    let value = config.to_value();
    let mut text = serde_json::to_string_pretty(&value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    text.push('\n');
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = tmp_path(path);
    match fs::write(&tmp, text.as_bytes()) {
        Ok(()) => match fs::rename(&tmp, path) {
            Ok(()) => Ok(()),
            Err(_) => {
                let _ = fs::remove_file(&tmp);
                fs::write(path, text.as_bytes())
            }
        },
        Err(_) => fs::write(path, text.as_bytes()),
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| CONFIG_FILE_NAME.to_string());
    path.with_file_name(format!("{name}.tmp"))
}

/// 把坏配置备份为 `config.json.bad`（原文件同时移走，随后由默认值重建）。
fn back_up_bad(path: &Path, warnings: &mut Vec<String>) -> PathBuf {
    let bad = bad_path(path);
    if let Some(parent) = bad.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&bad);
    match fs::rename(path, &bad) {
        Ok(()) => {
            warnings.push(format!("坏配置已备份为 {}", bad.display()));
        }
        Err(err) => match fs::copy(path, &bad) {
            Ok(_) => {
                let _ = fs::remove_file(path);
                warnings.push(format!("坏配置已复制备份为 {}（{err}）", bad.display()));
            }
            Err(err2) => {
                warnings.push(format!("备份坏配置到 {} 失败（{err2}）", bad.display()));
            }
        },
    }
    bad
}

pub fn bad_path(path: &Path) -> PathBuf {
    path.with_extension("json.bad")
}

impl Config {
    /// 序列化成 JSON 对象：已知字段 + 未知字段原样附加。
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("controller_url".into(), Value::String(self.controller_url.clone()));
        map.insert("secret".into(), Value::String(self.secret.clone()));
        map.insert("group".into(), Value::String(self.group.clone()));
        map.insert("interval_seconds".into(), Value::from(self.interval_seconds));
        map.insert("timeout_ms".into(), Value::from(self.timeout_ms));
        map.insert("fail_threshold".into(), Value::from(self.fail_threshold));
        map.insert("fail_window".into(), Value::from(self.fail_window));
        map.insert("test_url".into(), Value::String(self.test_url.clone()));
        map.insert(
            "regions".into(),
            Value::Array(self.regions.iter().cloned().map(Value::String).collect()),
        );
        map.insert("proxy_port".into(), Value::from(self.proxy_port));
        map.insert("clash_exe_path".into(), Value::String(self.clash_exe_path.clone()));
        map.insert("auto_switch".into(), Value::Bool(self.auto_switch));
        let mut pos = Map::new();
        pos.insert("x".into(), Value::from(self.window_pos.x));
        pos.insert("y".into(), Value::from(self.window_pos.y));
        map.insert("window_pos".into(), Value::Object(pos));
        for (key, value) in &self.extra {
            map.entry(key.clone()).or_insert_with(|| value.clone());
        }
        Value::Object(map)
    }
}

/// 将 JSON 对象合并进默认配置。返回 (配置, 是否有字段被补全/修正)。
fn merge_object(obj: &Map<String, Value>, fallback_pos: WindowPos, warnings: &mut Vec<String>) -> (Config, bool) {
    let mut cfg = Config::default();
    let mut changed = false;

    cfg.controller_url = take_string(obj, "controller_url", &cfg.controller_url, warnings, &mut changed);
    cfg.secret = take_string(obj, "secret", &cfg.secret, warnings, &mut changed);
    cfg.group = take_string(obj, "group", &cfg.group, warnings, &mut changed);
    cfg.interval_seconds = take_uint(obj, "interval_seconds", cfg.interval_seconds, 1, u32::MAX, warnings, &mut changed);
    cfg.timeout_ms = take_uint(obj, "timeout_ms", cfg.timeout_ms, 1, u32::MAX, warnings, &mut changed);
    cfg.fail_threshold = take_uint(obj, "fail_threshold", cfg.fail_threshold, 1, u32::MAX, warnings, &mut changed);
    cfg.fail_window = take_uint(obj, "fail_window", cfg.fail_window, 1, u32::MAX, warnings, &mut changed);
    cfg.test_url = take_string(obj, "test_url", &cfg.test_url, warnings, &mut changed);
    cfg.regions = take_regions(obj, &cfg.regions, warnings, &mut changed);
    cfg.proxy_port = take_uint(obj, "proxy_port", cfg.proxy_port as u32, 1, u16::MAX as u32, warnings, &mut changed) as u16;
    cfg.clash_exe_path = take_string(obj, "clash_exe_path", &cfg.clash_exe_path, warnings, &mut changed);
    cfg.auto_switch = take_bool(obj, "auto_switch", cfg.auto_switch, warnings, &mut changed);
    cfg.window_pos = take_window_pos(obj, fallback_pos, warnings, &mut changed);

    for (key, value) in obj {
        if !KNOWN_KEYS.contains(&key.as_str()) {
            cfg.extra.insert(key.clone(), value.clone());
        }
    }

    (cfg, changed)
}

fn take_string(obj: &Map<String, Value>, key: &str, default: &str, warnings: &mut Vec<String>, changed: &mut bool) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            warnings.push(format!("配置字段 {key} 类型不是字符串，已用默认值"));
            *changed = true;
            default.to_string()
        }
        None => {
            *changed = true;
            default.to_string()
        }
    }
}

fn take_uint(
    obj: &Map<String, Value>,
    key: &str,
    default: u32,
    min: u32,
    max: u32,
    warnings: &mut Vec<String>,
    changed: &mut bool,
) -> u32 {
    match obj.get(key) {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) if v >= min as u64 && v <= max as u64 => v as u32,
            _ => {
                warnings.push(format!("配置字段 {key} 超出范围（{min}..={max}），已用默认值 {default}"));
                *changed = true;
                default
            }
        },
        Some(_) => {
            warnings.push(format!("配置字段 {key} 不是整数，已用默认值 {default}"));
            *changed = true;
            default
        }
        None => {
            *changed = true;
            default
        }
    }
}

fn take_bool(obj: &Map<String, Value>, key: &str, default: bool, warnings: &mut Vec<String>, changed: &mut bool) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            warnings.push(format!("配置字段 {key} 不是布尔值，已用默认值 {default}"));
            *changed = true;
            default
        }
        None => {
            *changed = true;
            default
        }
    }
}

fn take_regions(obj: &Map<String, Value>, default: &[String], warnings: &mut Vec<String>, changed: &mut bool) -> Vec<String> {
    match obj.get("regions") {
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ => {
                        warnings.push("配置字段 regions 含非字符串元素，已用默认值".to_string());
                        *changed = true;
                        return default.to_vec();
                    }
                }
            }
            out
        }
        Some(_) => {
            warnings.push("配置字段 regions 不是字符串数组，已用默认值".to_string());
            *changed = true;
            default.to_vec()
        }
        None => {
            *changed = true;
            default.to_vec()
        }
    }
}

fn take_window_pos(obj: &Map<String, Value>, fallback: WindowPos, warnings: &mut Vec<String>, changed: &mut bool) -> WindowPos {
    match obj.get("window_pos") {
        Some(value) => match parse_window_pos(value) {
            Some(pos) => pos,
            None => {
                warnings.push("配置字段 window_pos 格式不对，已用默认位置".to_string());
                *changed = true;
                fallback
            }
        },
        None => {
            *changed = true;
            fallback
        }
    }
}

fn parse_window_pos(value: &Value) -> Option<WindowPos> {
    match value {
        Value::Object(map) => {
            let x = map.get("x")?.as_i64()?;
            let y = map.get("y")?.as_i64()?;
            if x < i32::MIN as i64 || x > i32::MAX as i64 || y < i32::MIN as i64 || y > i32::MAX as i64 {
                return None;
            }
            Some(WindowPos { x: x as i32, y: y as i32 })
        }
        Value::Array(items) if items.len() == 2 => {
            let x = items[0].as_i64()?;
            let y = items[1].as_i64()?;
            if x < i32::MIN as i64 || x > i32::MAX as i64 || y < i32::MIN as i64 || y > i32::MAX as i64 {
                return None;
            }
            Some(WindowPos { x: x as i32, y: y as i32 })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("clash-hud-cfg-{}-{}-{}", tag, std::process::id(), n));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
        fn file(&self) -> PathBuf {
            self.path.join("config.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn defaults_match_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.controller_url, "http://127.0.0.1:9097");
        assert_eq!(cfg.secret, "set-your-secret");
        assert_eq!(cfg.group, "节点选择");
        assert_eq!(cfg.interval_seconds, 30);
        assert_eq!(cfg.timeout_ms, 5000);
        assert_eq!(cfg.fail_threshold, 2);
        assert_eq!(cfg.fail_window, 3);
        assert_eq!(cfg.test_url, "http://cp.cloudflare.com/generate_204");
        assert_eq!(cfg.regions, vec!["HK", "SG", "TW", "JP", "US", "KR"]);
        assert_eq!(cfg.proxy_port, 7897);
        assert_eq!(cfg.clash_exe_path, r"D:\clash-verge\Clash Verge\clash-verge.exe");
        assert!(cfg.auto_switch);
        assert!(cfg.extra.is_empty());
    }

    #[test]
    fn missing_file_creates_complete_config() {
        let dir = TempDir::new("missing");
        let path = dir.file();
        let fallback = WindowPos { x: 1600, y: 24 };

        let outcome = load_or_create(&path, fallback);
        assert!(outcome.wrote_file);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert!(outcome.bad_backup.is_none());
        assert_eq!(outcome.config.window_pos, fallback);
        assert_eq!(outcome.config.interval_seconds, 30);

        let text = fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let map = value.as_object().unwrap();
        for key in KNOWN_KEYS {
            assert!(map.contains_key(key), "生成的文件缺少字段 {key}");
        }
        assert_eq!(map.len(), KNOWN_KEYS.len());
        assert_eq!(map["window_pos"], json!({"x": 1600, "y": 24}));
        assert_eq!(map["group"], json!("节点选择"));
        assert_eq!(map["regions"], json!(["HK", "SG", "TW", "JP", "US", "KR"]));

        // 二次加载不应再写文件，也不产生警告
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        let again = load_or_create(&path, WindowPos { x: 0, y: 0 });
        assert!(!again.wrote_file);
        assert!(again.warnings.is_empty(), "{:?}", again.warnings);
        assert_eq!(again.config, outcome.config);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
    }

    #[test]
    fn partial_file_fills_defaults_and_rewrites() {
        let dir = TempDir::new("partial");
        let path = dir.file();
        fs::write(
            &path,
            r#"{"interval_seconds": 5, "regions": ["HK", "JP"], "auto_switch": false}"#,
        )
        .unwrap();
        let fallback = WindowPos { x: 900, y: 40 };

        let outcome = load_or_create(&path, fallback);
        assert!(outcome.wrote_file);
        let cfg = &outcome.config;
        assert_eq!(cfg.interval_seconds, 5);
        assert_eq!(cfg.regions, vec!["HK", "JP"]);
        assert!(!cfg.auto_switch);
        // 缺失字段取默认值
        assert_eq!(cfg.controller_url, "http://127.0.0.1:9097");
        assert_eq!(cfg.secret, "set-your-secret");
        assert_eq!(cfg.group, "节点选择");
        assert_eq!(cfg.timeout_ms, 5000);
        assert_eq!(cfg.fail_threshold, 2);
        assert_eq!(cfg.fail_window, 3);
        assert_eq!(cfg.test_url, "http://cp.cloudflare.com/generate_204");
        assert_eq!(cfg.proxy_port, 7897);
        assert_eq!(cfg.clash_exe_path, r"D:\clash-verge\Clash Verge\clash-verge.exe");
        assert_eq!(cfg.window_pos, fallback);

        // 写回后是完整配置
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let map = value.as_object().unwrap();
        for key in KNOWN_KEYS {
            assert!(map.contains_key(key), "写回的文件缺少字段 {key}");
        }
        assert_eq!(map["interval_seconds"], json!(5));
        assert_eq!(map["auto_switch"], json!(false));
    }

    #[test]
    fn unknown_fields_are_preserved() {
        let dir = TempDir::new("unknown");
        let path = dir.file();
        fs::write(
            &path,
            r#"{
                "interval_seconds": 12,
                "future_feature": {"enabled": true, "level": 3},
                "note": "保留我",
                "window_pos": {"x": 100, "y": 200}
            }"#,
        )
        .unwrap();

        let outcome = load_or_create(&path, WindowPos::default());
        assert!(outcome.wrote_file);
        assert_eq!(outcome.config.interval_seconds, 12);
        assert_eq!(outcome.config.extra.len(), 2);
        assert_eq!(outcome.config.extra["future_feature"], json!({"enabled": true, "level": 3}));
        assert_eq!(outcome.config.extra["note"], json!("保留我"));

        // 写回文件里未知字段原样保留
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let map = value.as_object().unwrap();
        assert_eq!(map["future_feature"], json!({"enabled": true, "level": 3}));
        assert_eq!(map["note"], json!("保留我"));
        assert_eq!(map["interval_seconds"], json!(12));
        assert_eq!(map["proxy_port"], json!(7897));
        assert_eq!(map["window_pos"], json!({"x": 100, "y": 200}));

        // 再次加载仍保留
        let again = load_or_create(&path, WindowPos::default());
        assert!(!again.wrote_file);
        assert_eq!(again.config.extra["future_feature"], json!({"enabled": true, "level": 3}));
    }

    #[test]
    fn bad_json_is_backed_up_and_replaced_with_defaults() {
        let dir = TempDir::new("badjson");
        let path = dir.file();
        let original = "{ this is not json ]]";
        fs::write(&path, original).unwrap();
        let fallback = WindowPos { x: 500, y: 60 };

        let outcome = load_or_create(&path, fallback);
        assert!(outcome.wrote_file);
        assert!(!outcome.warnings.is_empty());
        let bad = outcome.bad_backup.expect("应生成 .bad 备份");
        assert_eq!(bad, dir.path.join("config.json.bad"));
        assert_eq!(fs::read_to_string(&bad).unwrap(), original);

        // 配置文件已按默认值重建
        let cfg = &outcome.config;
        assert_eq!(cfg.interval_seconds, 30);
        assert_eq!(cfg.group, "节点选择");
        assert_eq!(cfg.window_pos, fallback);
        let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let map = value.as_object().unwrap();
        for key in KNOWN_KEYS {
            assert!(map.contains_key(key));
        }
        assert_eq!(map.len(), KNOWN_KEYS.len());
    }

    #[test]
    fn non_object_json_is_treated_as_bad() {
        let dir = TempDir::new("array");
        let path = dir.file();
        fs::write(&path, "[1, 2, 3]").unwrap();
        let outcome = load_or_create(&path, WindowPos::default());
        assert!(outcome.wrote_file);
        assert!(outcome.bad_backup.is_some());
        assert_eq!(fs::read_to_string(dir.path.join("config.json.bad")).unwrap(), "[1, 2, 3]");
        assert_eq!(outcome.config.interval_seconds, 30);
    }

    #[test]
    fn bad_field_types_fall_back_to_defaults() {
        let dir = TempDir::new("badtypes");
        let path = dir.file();
        fs::write(
            &path,
            r#"{
                "interval_seconds": "fast",
                "timeout_ms": -5,
                "fail_threshold": 0,
                "proxy_port": 70000,
                "regions": ["HK", 3],
                "auto_switch": "yes",
                "window_pos": "top-right",
                "controller_url": 123
            }"#,
        )
        .unwrap();
        let fallback = WindowPos { x: 720, y: 48 };
        let outcome = load_or_create(&path, fallback);
        let cfg = &outcome.config;
        assert_eq!(cfg.interval_seconds, 30);
        assert_eq!(cfg.timeout_ms, 5000);
        assert_eq!(cfg.fail_threshold, 2);
        assert_eq!(cfg.proxy_port, 7897);
        assert_eq!(cfg.regions, vec!["HK", "SG", "TW", "JP", "US", "KR"]);
        assert!(cfg.auto_switch);
        assert_eq!(cfg.window_pos, fallback);
        assert_eq!(cfg.controller_url, "http://127.0.0.1:9097");
        assert!(outcome.warnings.len() >= 8);
        assert!(outcome.wrote_file);
    }

    #[test]
    fn window_pos_accepts_object_and_array_and_roundtrips() {
        let dir = TempDir::new("winpos");
        let path = dir.file();
        fs::write(&path, r#"{"window_pos": [321, -45]}"#).unwrap();
        let outcome = load_or_create(&path, WindowPos { x: 1, y: 2 });
        assert_eq!(outcome.config.window_pos, WindowPos { x: 321, y: -45 });
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["window_pos"], json!({"x": 321, "y": -45}));

        let again = load_or_create(&path, WindowPos::default());
        assert_eq!(again.config.window_pos, WindowPos { x: 321, y: -45 });
        assert!(!again.wrote_file);
    }

    #[test]
    fn save_then_load_preserves_extra_and_window_pos() {
        let dir = TempDir::new("roundtrip");
        let path = dir.file();
        let mut cfg = Config::default();
        cfg.interval_seconds = 45;
        cfg.auto_switch = false;
        cfg.window_pos = WindowPos { x: 1300, y: 88 };
        cfg.extra.insert("custom".into(), json!({"k": [1, 2, 3]}));
        save(&path, &cfg).unwrap();

        let outcome = load_or_create(&path, WindowPos::default());
        assert!(!outcome.wrote_file);
        assert_eq!(outcome.config, cfg);
    }

    #[test]
    fn default_window_pos_is_top_right() {
        let pos = default_window_pos(1920, 0, 260, 24);
        assert_eq!(pos, WindowPos { x: 1636, y: 24 });
    }
}
