//! 首次使用的自动探测：尽量少让用户手填配置（2026-12-30）。
//!
//! 只读、不改 Clash Verge 的任何文件。数据来源：
//! - Clash Verge 的运行配置 `clash-verge.yaml`（优先）与 `config.yaml`：
//!   `%APPDATA%\io.github.clash-verge-rev.clash-verge-rev\`（老版本 `%APPDATA%\clash-verge\`）；
//!   读顶层 `external-controller` / `secret` / `mixed-port`；
//! - `clash-verge.exe` 路径：优先取正在运行的进程映像路径，其次试常见安装目录。
//!
//! 只填「配置里留空 / 仍是默认值」的项，用户显式改过的值一律不覆盖。
//! 探测结果只进内存配置（运行中保存配置时自然带上）；**任何密钥值都不写进日志**。

use crate::config::Config;
use std::path::PathBuf;

/// 从 Clash Verge 配置里读到的三项。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VergeSettings {
    /// 规范化后的 `http://host:port`。
    pub controller: Option<String>,
    pub secret: Option<String>,
    pub mixed_port: Option<u16>,
}

/// 解析 Clash Verge / mihomo 配置文本里**顶层**（不缩进）的三个键。
/// 缩进的同名键（例如某个代理配置里的 `secret:`）不算；加引号的值会去引号。
pub fn parse_verge_yaml(text: &str) -> VergeSettings {
    let mut out = VergeSettings::default();
    for raw in text.lines() {
        // 只看顶层键：YAML 顶层键不缩进。
        if raw.starts_with(char::is_whitespace) {
            continue;
        }
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = strip_yaml_scalar(value);
        if value.is_empty() {
            continue;
        }
        match key {
            "external-controller" if out.controller.is_none() => {
                out.controller = normalize_controller(&value);
            }
            "secret" if out.secret.is_none() => out.secret = Some(value),
            "mixed-port" if out.mixed_port.is_none() => out.mixed_port = value.parse::<u16>().ok(),
            _ => {}
        }
    }
    out
}

/// 去掉 YAML 标量两端的引号或行内注释（足够应付 Clash Verge 生成的三行简单值）。
fn strip_yaml_scalar(v: &str) -> String {
    let v = v.trim();
    if let Some(rest) = v.strip_prefix('\'') {
        return rest.split('\'').next().unwrap_or("").trim().to_string();
    }
    if let Some(rest) = v.strip_prefix('"') {
        return rest.split('"').next().unwrap_or("").trim().to_string();
    }
    v.split(" #").next().unwrap_or("").trim().to_string()
}

/// `127.0.0.1:9097` / `0.0.0.0:9097` / 已是 URL → `http://host:port`。
pub fn normalize_controller(value: &str) -> Option<String> {
    let v = value.trim().trim_end_matches('/');
    if v.is_empty() {
        return None;
    }
    if v.starts_with("http://") || v.starts_with("https://") {
        return Some(v.to_string());
    }
    let (host, port) = v.rsplit_once(':')?;
    if port.trim().is_empty() || !port.trim().chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let host = host.trim();
    let host = if host.is_empty() || host == "0.0.0.0" || host == "::" || host == "[::]" {
        "127.0.0.1"
    } else {
        host
    };
    Some(format!("http://{host}:{}", port.trim()))
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// 候选的 Clash Verge 数据目录（按优先级）。
pub fn verge_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(appdata) = env_path("APPDATA") {
        dirs.push(appdata.join("io.github.clash-verge-rev.clash-verge-rev"));
        dirs.push(appdata.join("clash-verge"));
    }
    if let Some(local) = env_path("LOCALAPPDATA") {
        dirs.push(local.join("io.github.clash-verge-rev.clash-verge-rev"));
        dirs.push(local.join("clash-verge"));
    }
    dirs
}

/// 依次读候选目录里的 `clash-verge.yaml` / `config.yaml`，逐字段合并第一份可用值。
/// 返回「合并后的设置 + 第一个贡献了字段的文件路径」。
pub fn read_verge_settings(dirs: &[PathBuf]) -> Option<(VergeSettings, PathBuf)> {
    let mut acc = VergeSettings::default();
    let mut first: Option<PathBuf> = None;
    for dir in dirs {
        for name in ["clash-verge.yaml", "config.yaml"] {
            let path = dir.join(name);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let s = parse_verge_yaml(&text);
            if s.controller.is_none() && s.secret.is_none() && s.mixed_port.is_none() {
                continue;
            }
            if first.is_none() {
                first = Some(path);
            }
            if acc.controller.is_none() {
                acc.controller = s.controller;
            }
            if acc.secret.is_none() {
                acc.secret = s.secret;
            }
            if acc.mixed_port.is_none() {
                acc.mixed_port = s.mixed_port;
            }
        }
    }
    first.map(|p| (acc, p))
}

/// 常见安装目录候选（`clash-verge.exe`；Windows 文件名大小写不敏感）。
pub fn candidate_clash_exe_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(local) = env_path("LOCALAPPDATA") {
        out.push(
            local
                .join("Programs")
                .join("Clash Verge")
                .join("clash-verge.exe"),
        );
        out.push(
            local
                .join("Programs")
                .join("clash-verge")
                .join("clash-verge.exe"),
        );
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(pf) = env_path(var) {
            out.push(pf.join("Clash Verge").join("clash-verge.exe"));
        }
    }
    out
}

/// 在候选列表里取第一个存在的文件。
pub fn first_existing(candidates: &[PathBuf]) -> Option<String> {
    candidates
        .iter()
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// 探测 `clash-verge.exe` 路径：优先运行中的进程，其次常见安装目录。
pub fn detect_clash_exe_path() -> Option<String> {
    if let Some(running) = crate::clash_proc::running_exe_path() {
        return Some(running);
    }
    first_existing(&candidate_clash_exe_paths())
}

/// 把探测到的值填进**内存**配置（只填空值 / 仍是默认值的项）。
/// 返回给日志用的说明行（**不含密钥值**）。
pub fn apply(cfg: &mut Config) -> Vec<String> {
    let mut notes = Vec::new();
    let defaults = Config::default();

    if let Some((s, path)) = read_verge_settings(&verge_data_dirs()) {
        let from = path.display().to_string();
        if cfg.controller_url == defaults.controller_url {
            if let Some(c) = &s.controller {
                if c != &cfg.controller_url {
                    cfg.controller_url = c.clone();
                    notes.push(format!("controller_url={c}（自动读取 {from}）"));
                }
            }
        }
        if cfg.secret.trim().is_empty() {
            if let Some(sec) = &s.secret {
                cfg.secret = sec.clone();
                notes.push(format!("secret 已自动读取（{from}）"));
            }
        }
        if cfg.proxy_port == defaults.proxy_port {
            if let Some(port) = s.mixed_port {
                if port != cfg.proxy_port {
                    cfg.proxy_port = port;
                    notes.push(format!("proxy_port={port}（自动读取 {from}）"));
                }
            }
        }
    }

    if cfg.clash_exe_path.trim().is_empty() {
        if let Some(exe) = detect_clash_exe_path() {
            cfg.clash_exe_path = exe.clone();
            notes.push(format!("clash_exe_path={exe}（自动探测）"));
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clash-hud-autodetect-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_top_level_controller_secret_and_mixed_port() {
        let text = "\
# comment
mixed-port: 7897
external-controller: 127.0.0.1:9097
secret: \"my-secret-123\"
proxies:
  - name: x
    secret: nested-should-be-ignored
external-controller-cors:
  allow-origins: ['*']
";
        let s = parse_verge_yaml(text);
        assert_eq!(s.controller.as_deref(), Some("http://127.0.0.1:9097"));
        assert_eq!(s.secret.as_deref(), Some("my-secret-123"));
        assert_eq!(s.mixed_port, Some(7897));
    }

    #[test]
    fn normalizes_controller_hosts() {
        assert_eq!(
            normalize_controller("0.0.0.0:9097").as_deref(),
            Some("http://127.0.0.1:9097")
        );
        assert_eq!(
            normalize_controller(":9966").as_deref(),
            Some("http://127.0.0.1:9966")
        );
        assert_eq!(
            normalize_controller("http://127.0.0.1:9097/").as_deref(),
            Some("http://127.0.0.1:9097")
        );
        assert_eq!(normalize_controller("not-a-host-port"), None);
        assert_eq!(normalize_controller("  "), None);
    }

    #[test]
    fn reads_and_merges_across_candidate_dirs() {
        let a = temp_dir("a");
        let b = temp_dir("b");
        fs::write(
            a.join("clash-verge.yaml"),
            "external-controller: 127.0.0.1:9097\n",
        )
        .unwrap();
        fs::write(
            b.join("config.yaml"),
            "secret: from-config\nmixed-port: 7890\n",
        )
        .unwrap();
        let (s, first) = read_verge_settings(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(s.controller.as_deref(), Some("http://127.0.0.1:9097"));
        assert_eq!(s.secret.as_deref(), Some("from-config"));
        assert_eq!(s.mixed_port, Some(7890));
        assert_eq!(first, a.join("clash-verge.yaml"));
        assert!(read_verge_settings(&[temp_dir("empty")]).is_none());
        let _ = fs::remove_dir_all(a);
        let _ = fs::remove_dir_all(b);
    }

    #[test]
    fn first_existing_picks_the_first_file_on_disk() {
        let dir = temp_dir("exe");
        let exe = dir.join("clash-verge.exe");
        fs::write(&exe, b"stub").unwrap();
        let missing = dir.join("nope.exe");
        assert_eq!(
            first_existing(&[missing, exe.clone()]).as_deref(),
            Some(exe.to_string_lossy().as_ref())
        );
        assert_eq!(first_existing(&[dir.join("nope.exe")]), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn apply_only_fills_blank_or_default_fields() {
        let mut cfg = Config::default();
        // secret / clash_exe_path 默认就是空
        assert!(cfg.secret.is_empty());
        assert!(cfg.clash_exe_path.is_empty());

        // 用户显式改过的值不能被覆盖
        let mut explicit = Config::default();
        explicit.secret = "user-secret".to_string();
        explicit.clash_exe_path = r"C:\custom\clash-verge.exe".to_string();
        explicit.controller_url = "http://127.0.0.1:12345".to_string();
        explicit.proxy_port = 7890;
        let _ = apply(&mut explicit);
        assert_eq!(explicit.secret, "user-secret");
        assert_eq!(explicit.clash_exe_path, r"C:\custom\clash-verge.exe");
        assert_eq!(explicit.controller_url, "http://127.0.0.1:12345");
        assert_eq!(explicit.proxy_port, 7890);
    }

    #[test]
    fn local_machine_verge_settings_are_parseable_when_present() {
        // 本机装了 Clash Verge 时能读到；没装（CI/别的机器）则跳过
        if let Some((s, _)) = read_verge_settings(&verge_data_dirs()) {
            if let Some(c) = s.controller {
                assert!(c.starts_with("http://") || c.starts_with("https://"), "{c}");
            }
        }
    }
}
