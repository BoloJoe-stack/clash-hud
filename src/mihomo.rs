//! mihomo（Clash Verge 内核）REST 控制端口的最小 HTTP/1.1 客户端。
//!
//! 控制端口是本机明文 HTTP，不引入 reqwest/tokio/ureq，直接用 `std::net::TcpStream`：
//! - 支持 GET / PUT；`Connection: close`；
//! - 响应支持 Content-Length、Transfer-Encoding: chunked、以及读到 EOF 三种定界；
//! - 响应体按 UTF-8 JSON 解析；
//! - 路径里的代理/组名与 query 参数按 RFC 3986 做 percent-encode（空格为 `%20`，非 ASCII 按 UTF-8 字节编码）；
//! - `secret` 非空时发送 `Authorization: Bearer <secret>`；为空时不发送 Authorization 头；
//! - 错误按类型区分：401 → `Unauthorized`，非 2xx → `HttpStatus`，读写/连接超时 → `Timeout`，
//!   连接失败（含拒绝连接）→ `Connect`，响应/JSON 解析失败 → `Decode`。

use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// mihomo 客户端错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MihomoError {
    /// HTTP 401（secret 错误或未授权）。
    Unauthorized,
    /// 非 2xx 状态码。
    HttpStatus(u16),
    /// 连接、写入或读取超时。
    Timeout,
    /// 连接失败（含连接被拒绝、eof 等），消息里带原因。
    Connect(String),
    /// 响应体不是合法 JSON 或缺少所需字段。
    Decode(String),
    /// controller_url 配置不合法（非 http、端口/主机无法解析等）。
    InvalidUrl(String),
}

impl fmt::Display for MihomoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MihomoError::Unauthorized => write!(f, "HTTP 401 未授权（secret 错误或未填写）"),
            MihomoError::HttpStatus(code) => write!(f, "HTTP 状态码 {code}"),
            MihomoError::Timeout => write!(f, "请求超时"),
            MihomoError::Connect(msg) => write!(f, "连接失败: {msg}"),
            MihomoError::Decode(msg) => write!(f, "响应解析失败: {msg}"),
            MihomoError::InvalidUrl(msg) => write!(f, "controller_url 无效: {msg}"),
        }
    }
}

impl std::error::Error for MihomoError {}

/// `GET /proxies` 中单个代理/组的摘要信息。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ProxyInfo {
    pub name: String,
    /// mihomo 返回的 `type`，如 `Selector` / `URLTest` / `Trojan` / `Direct`。
    pub kind: String,
    /// 仅组有：当前选中项。
    pub now: Option<String>,
    /// 仅组有：全部成员。
    pub all: Vec<String>,
}

/// `GET /proxies/{group}` 的组信息。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct GroupInfo {
    pub name: String,
    pub kind: String,
    pub now: String,
    pub all: Vec<String>,
}

/// 该 mihomo `type` 是否是「具体节点」。
///
/// 策略组类型（Selector/URLTest/Fallback/LoadBalance/Relay/Smart）与内建出口
/// （DIRECT/REJECT/PASS/COMPATIBLE 等）都返回 `false`；类型未知或为空也按 `false` 处理（保守）。
pub fn is_concrete_node_type(kind: &str) -> bool {
    let k = kind.trim().to_ascii_uppercase();
    !matches!(
        k.as_str(),
        "" | "SELECTOR"
            | "SELECT"
            | "URLTEST"
            | "FALLBACK"
            | "LOADBALANCE"
            | "RELAY"
            | "SMART"
            | "DIRECT"
            | "REJECT"
            | "REJECT-DROP"
            | "PASS"
            | "COMPATIBLE"
            | "DNS"
    )
}

/// RFC 3986 percent-encode（unreserved：`A-Z a-z 0-9 - . _ ~` 原样保留，其余按 UTF-8 字节 `%XX`）。
pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() * 3);
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

/// mihomo 控制端口客户端。
#[derive(Debug, Clone)]
pub struct MihomoClient {
    base_url: String,
    secret: String,
    timeout: Duration,
}

impl MihomoClient {
    pub fn new(base_url: &str, secret: &str, timeout: Duration) -> Self {
        Self {
            base_url: base_url.to_string(),
            secret: secret.to_string(),
            timeout,
        }
    }

    /// `GET /proxies`：全量代理与组的类型/成员表（用于识别真节点 vs 子组）。
    pub fn proxies_all(&self) -> Result<HashMap<String, ProxyInfo>, MihomoError> {
        let parsed = parse_base_url(&self.base_url)?;
        let path = join_path(&parsed.base_path, "/proxies");
        let body = self.request(&parsed, "GET", &path, None)?;
        let value = parse_json(&body)?;
        let proxies = value
            .get("proxies")
            .and_then(|v| v.as_object())
            .ok_or_else(|| MihomoError::Decode("响应缺少 proxies 对象".to_string()))?;
        let mut out = HashMap::with_capacity(proxies.len());
        for (name, value) in proxies {
            let Some(obj) = value.as_object() else {
                continue;
            };
            let kind = obj
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let now = obj.get("now").and_then(|v| v.as_str()).map(|s| s.to_string());
            let all = obj
                .get("all")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            out.insert(
                name.clone(),
                ProxyInfo {
                    name: name.clone(),
                    kind,
                    now,
                    all,
                },
            );
        }
        Ok(out)
    }

    /// `GET /proxies/{group}`：读取策略组信息（`now` 为当前选中项，`all` 为成员列表）。
    pub fn group(&self, name: &str) -> Result<GroupInfo, MihomoError> {
        let parsed = parse_base_url(&self.base_url)?;
        let path = join_path(&parsed.base_path, &format!("/proxies/{}", percent_encode(name)));
        let body = self.request(&parsed, "GET", &path, None)?;
        let value = parse_json(&body)?;
        let obj = value
            .as_object()
            .ok_or_else(|| MihomoError::Decode("组信息不是 JSON 对象".to_string()))?;
        let kind = obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let now = obj
            .get("now")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let all = obj
            .get("all")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        Ok(GroupInfo {
            name: name.to_string(),
            kind,
            now,
            all,
        })
    }

    /// `GET /proxies/{node}/delay?url={test_url}&timeout={timeout_ms}`：返回延迟毫秒数。
    ///
    /// 失败（非 200 / 超时 / 错误 JSON）以 `Err` 返回，由调用方视为本次测速失败。
    pub fn delay(&self, node: &str, test_url: &str, timeout_ms: u32) -> Result<u32, MihomoError> {
        let parsed = parse_base_url(&self.base_url)?;
        let path = join_path(
            &parsed.base_path,
            &format!(
                "/proxies/{}/delay?url={}&timeout={}",
                percent_encode(node),
                percent_encode(test_url),
                timeout_ms
            ),
        );
        let body = self.request(&parsed, "GET", &path, None)?;
        let value = parse_json(&body)?;
        let delay = value
            .get("delay")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| MihomoError::Decode("响应缺少 delay 数值".to_string()))?;
        u32::try_from(delay).map_err(|_| MihomoError::Decode(format!("delay 超出范围: {delay}")))
    }

    /// `PUT /proxies/{group}`，body `{"name": "<node>"}`：切换组的当前选中项。
    #[allow(dead_code)]
    pub fn select(&self, group: &str, node: &str) -> Result<(), MihomoError> {
        let parsed = parse_base_url(&self.base_url)?;
        let path = join_path(&parsed.base_path, &format!("/proxies/{}", percent_encode(group)));
        let body = serde_json::json!({ "name": node }).to_string();
        self.request(&parsed, "PUT", &path, Some(body.as_bytes()))?;
        Ok(())
    }

    fn request(
        &self,
        parsed: &ParsedUrl,
        method: &str,
        target: &str,
        body: Option<&[u8]>,
    ) -> Result<Vec<u8>, MihomoError> {
        let timeout = if self.timeout.is_zero() {
            Duration::from_millis(1)
        } else {
            self.timeout
        };
        let mut stream = connect_stream(&parsed.host, parsed.port, timeout)?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let _ = stream.set_nodelay(true);

        let mut request = Vec::with_capacity(256 + body.map_or(0, |b| b.len()));
        request.extend_from_slice(method.as_bytes());
        request.push(b' ');
        request.extend_from_slice(target.as_bytes());
        request.extend_from_slice(b" HTTP/1.1\r\n");
        let _ = write!(request, "Host: {}\r\n", parsed.authority);
        if !self.secret.is_empty() {
            let _ = write!(request, "Authorization: Bearer {}\r\n", self.secret);
        }
        request.extend_from_slice(b"Accept: application/json\r\n");
        request.extend_from_slice(b"Connection: close\r\n");
        if let Some(body) = body {
            request.extend_from_slice(b"Content-Type: application/json\r\n");
            let _ = write!(request, "Content-Length: {}\r\n", body.len());
        }
        request.extend_from_slice(b"\r\n");
        if let Some(body) = body {
            request.extend_from_slice(body);
        }

        stream
            .write_all(&request)
            .and_then(|_| stream.flush())
            .map_err(map_io_error)?;

        let response = read_response(&mut stream)?;
        match response.status {
            401 => Err(MihomoError::Unauthorized),
            status if (200..300).contains(&status) => Ok(response.body),
            status => Err(MihomoError::HttpStatus(status)),
        }
    }
}

struct ParsedUrl {
    host: String,
    port: u16,
    /// 用于 Host 请求头（保留用户写的 host[:port]）。
    authority: String,
    /// 规范化后的路径前缀：空串或 `/prefix`（无尾斜杠）。
    base_path: String,
}

fn parse_base_url(base_url: &str) -> Result<ParsedUrl, MihomoError> {
    let trimmed = base_url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Err(MihomoError::InvalidUrl(
            "只支持 http://（本机 mihomo 控制端口为明文 HTTP）".to_string(),
        ));
    }
    let rest = if lower.starts_with("http://") {
        &trimmed[7..]
    } else {
        return Err(MihomoError::InvalidUrl(format!(
            "必须以 http:// 开头: {base_url}"
        )));
    };
    if rest.is_empty() {
        return Err(MihomoError::InvalidUrl("缺少主机地址".to_string()));
    }
    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(MihomoError::InvalidUrl("缺少主机地址".to_string()));
    }
    // 去掉可能的 userinfo（本机端口一般没有，出现时取 @ 之后）
    let host_port = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);

    let (host, port_str) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| MihomoError::InvalidUrl("IPv6 地址缺少 ]".to_string()))?;
        let host = &after_bracket[..end];
        let tail = &after_bracket[end + 1..];
        let port = match tail.strip_prefix(':') {
            Some(p) => Some(p),
            None if tail.is_empty() => None,
            None => {
                return Err(MihomoError::InvalidUrl(format!(
                    "IPv6 地址后有多余字符: {host_port}"
                )))
            }
        };
        (host, port)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        if h.contains(':') {
            // 未加方括号的 IPv6，如 ::1
            (host_port, None)
        } else {
            (h, Some(p))
        }
    } else {
        (host_port, None)
    };

    let port = match port_str {
        Some(p) if !p.is_empty() => p
            .parse::<u16>()
            .map_err(|_| MihomoError::InvalidUrl(format!("端口不合法: {p}")))?,
        _ => 80,
    };
    if host.is_empty() {
        return Err(MihomoError::InvalidUrl("缺少主机地址".to_string()));
    }

    let base_path = raw_path.trim_end_matches('/').to_string();
    Ok(ParsedUrl {
        host: host.to_string(),
        port,
        authority: host_port.to_string(),
        base_path,
    })
}

fn join_path(base_path: &str, endpoint: &str) -> String {
    let endpoint = if endpoint.starts_with('/') {
        endpoint.to_string()
    } else {
        format!("/{endpoint}")
    };
    format!("{base_path}{endpoint}")
}

fn connect_stream(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, MihomoError> {
    let addrs: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        (host, port)
            .to_socket_addrs()
            .map_err(|e| MihomoError::Connect(format!("解析主机 {host} 失败: {e}")))?
            .collect()
    };
    if addrs.is_empty() {
        return Err(MihomoError::Connect(format!("主机 {host} 没有可用地址")));
    }
    let mut last_err: Option<MihomoError> = None;
    for addr in addrs {
        match connect_addr_timeout(addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| MihomoError::Connect(format!("连接 {host}:{port} 失败"))))
}

/// 带超时的 TCP 连接。
///
/// 不用 `TcpStream::connect_timeout`：在 Windows 上它把「连接被拒绝」也报成 `TimedOut`，
/// 无法区分「端口没开」与「主机超时」。这里用 Winsock 非阻塞 connect + `WSAPoll` +
/// `getsockopt(SO_ERROR)`，拒绝连接能准确映射为 `Connect`。
#[cfg(windows)]
fn connect_addr_timeout(addr: SocketAddr, timeout: Duration) -> Result<TcpStream, MihomoError> {
    use std::os::windows::io::{FromRawSocket, RawSocket};
    use std::sync::Once;
    use windows::core::PSTR;
    use windows::Win32::Networking::WinSock::{
        closesocket, connect, getsockopt, ioctlsocket, socket, WSAGetLastError, WSAPoll,
        IN6_ADDR, IN6_ADDR_0, IN_ADDR, IN_ADDR_0, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
        SOCKADDR_IN6_0, AF_INET, AF_INET6, FIONBIO, IPPROTO_TCP, POLLOUT, SOCKET_ERROR,
        SOCK_STREAM, SOL_SOCKET, SO_ERROR, WSAEALREADY, WSAEINPROGRESS,
        WSAEWOULDBLOCK, WSADATA, WSAPOLLFD,
    };

    static WSA_INIT: Once = Once::new();
    WSA_INIT.call_once(|| unsafe {
        let mut data = WSADATA::default();
        let _ = windows::Win32::Networking::WinSock::WSAStartup(0x0202, &mut data);
    });

    let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
    let family = match addr {
        SocketAddr::V4(_) => AF_INET,
        SocketAddr::V6(_) => AF_INET6,
    };
    let sock = match unsafe { socket(family.0 as i32, SOCK_STREAM, IPPROTO_TCP.0) } {
        Ok(sock) => sock,
        Err(err) => return Err(MihomoError::Connect(format!("创建 socket 失败: {err}"))),
    };

    let mut nonblocking: u32 = 1;
    if unsafe { ioctlsocket(sock, FIONBIO, &mut nonblocking) } == SOCKET_ERROR {
        let code = unsafe { WSAGetLastError() };
        unsafe {
            closesocket(sock);
        }
        return Err(MihomoError::Connect(format!(
            "设置非阻塞模式失败: WSA {}",
            code.0
        )));
    }

    let rc = match addr {
        SocketAddr::V4(v4) => {
            let sin = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_port: v4.port().to_be(),
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(v4.ip().octets()),
                    },
                },
                sin_zero: [0; 8],
            };
            unsafe {
                connect(
                    sock,
                    &sin as *const SOCKADDR_IN as *const SOCKADDR,
                    core::mem::size_of::<SOCKADDR_IN>() as i32,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let sin6 = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: v6.ip().octets(),
                    },
                },
                Anonymous: SOCKADDR_IN6_0 {
                    sin6_scope_id: v6.scope_id(),
                },
            };
            unsafe {
                connect(
                    sock,
                    &sin6 as *const SOCKADDR_IN6 as *const SOCKADDR,
                    core::mem::size_of::<SOCKADDR_IN6>() as i32,
                )
            }
        }
    };

    if rc == SOCKET_ERROR {
        let code = unsafe { WSAGetLastError() };
        if code != WSAEWOULDBLOCK && code != WSAEINPROGRESS && code != WSAEALREADY {
            unsafe {
                closesocket(sock);
            }
            return Err(map_wsa_connect_error(&addr, code.0));
        }
    }

    // 等待连接完成（可写或出错都会让 WSAPoll 返回）
    let mut pfd = WSAPOLLFD {
        fd: sock,
        events: POLLOUT,
        revents: POLLOUT,
    };
    let polled = unsafe { WSAPoll(&mut pfd, 1, timeout_ms) };
    if polled == 0 {
        unsafe {
            closesocket(sock);
        }
        return Err(MihomoError::Timeout);
    }
    if polled < 0 {
        let code = unsafe { WSAGetLastError() };
        unsafe {
            closesocket(sock);
        }
        return Err(MihomoError::Connect(format!(
            "等待连接失败: WSA {}",
            code.0
        )));
    }

    let mut so_error: i32 = 0;
    let mut opt_len = core::mem::size_of::<i32>() as i32;
    let got = unsafe {
        getsockopt(
            sock,
            SOL_SOCKET,
            SO_ERROR,
            PSTR(&mut so_error as *mut i32 as *mut u8),
            &mut opt_len,
        )
    };
    if got != 0 {
        let code = unsafe { WSAGetLastError() };
        unsafe {
            closesocket(sock);
        }
        return Err(MihomoError::Connect(format!(
            "读取 SO_ERROR 失败: WSA {}",
            code.0
        )));
    }
    if so_error != 0 {
        unsafe {
            closesocket(sock);
        }
        return Err(map_wsa_connect_error(&addr, so_error));
    }

    let mut blocking: u32 = 0;
    let _ = unsafe { ioctlsocket(sock, FIONBIO, &mut blocking) };
    let raw = sock.0 as RawSocket;
    Ok(unsafe { TcpStream::from_raw_socket(raw) })
}

#[cfg(windows)]
fn map_wsa_connect_error(addr: &SocketAddr, code: i32) -> MihomoError {
    use windows::Win32::Networking::WinSock::{
        WSAECONNREFUSED, WSAETIMEDOUT, WSAEHOSTUNREACH, WSAENETUNREACH,
    };
    let err = windows::Win32::Networking::WinSock::WSA_ERROR(code);
    if err == WSAECONNREFUSED {
        MihomoError::Connect(format!("连接 {addr} 被拒绝"))
    } else if err == WSAETIMEDOUT {
        MihomoError::Timeout
    } else if err == WSAEHOSTUNREACH || err == WSAENETUNREACH {
        MihomoError::Connect(format!("连接 {addr} 失败: 主机/网络不可达"))
    } else {
        MihomoError::Connect(format!("连接 {addr} 失败: WSA {code}"))
    }
}

#[cfg(not(windows))]
fn connect_addr_timeout(addr: SocketAddr, timeout: Duration) -> Result<TcpStream, MihomoError> {
    TcpStream::connect_timeout(&addr, timeout).map_err(|err| match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => MihomoError::Timeout,
        ErrorKind::ConnectionRefused => MihomoError::Connect(format!("连接 {addr} 被拒绝")),
        _ => MihomoError::Connect(format!("连接 {addr} 失败: {err}")),
    })
}

fn map_io_error(err: io::Error) -> MihomoError {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => MihomoError::Timeout,
        _ => MihomoError::Connect(format!("网络 I/O 失败: {err}")),
    }
}

fn parse_json(body: &[u8]) -> Result<Value, MihomoError> {
    serde_json::from_slice::<Value>(body)
        .map_err(|e| MihomoError::Decode(format!("JSON 解析失败: {e}")))
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_more(stream: &mut TcpStream, buf: &mut Vec<u8>, tmp: &mut [u8]) -> Result<usize, MihomoError> {
    loop {
        match stream.read(tmp) {
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                return Ok(n);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(map_io_error(err)),
        }
    }
}

fn read_response(stream: &mut TcpStream) -> Result<HttpResponse, MihomoError> {
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(MihomoError::Decode("响应头超过 64KB".to_string()));
        }
        let n = read_more(stream, &mut buf, &mut tmp)?;
        if n == 0 {
            if buf.is_empty() {
                return Err(MihomoError::Connect("连接被关闭，未收到任何响应".to_string()));
            }
            return Err(MihomoError::Decode("响应在头部结束前被关闭".to_string()));
        }
    };

    let header_bytes = &buf[..header_end - 4];
    let header_text = std::str::from_utf8(header_bytes)
        .map_err(|e| MihomoError::Decode(format!("响应头不是合法 UTF-8: {e}")))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(MihomoError::Decode(format!(
            "无法识别的状态行: {status_line}"
        )));
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| MihomoError::Decode(format!("无法解析状态码: {status_line}")))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "content-length" => {
                if let Ok(len) = value.parse::<usize>() {
                    content_length = Some(len);
                }
            }
            "transfer-encoding" => {
                if value.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                }
            }
            _ => {}
        }
    }

    let mut raw_body = buf[header_end..].to_vec();
    let body = if chunked {
        loop {
            match decode_chunked(&raw_body)? {
                Some(decoded) => break decoded,
                None => {
                    let n = read_more(stream, &mut raw_body, &mut tmp)?;
                    if n == 0 {
                        return Err(MihomoError::Decode("chunked 响应体不完整".to_string()));
                    }
                }
            }
        }
    } else if let Some(len) = content_length {
        while raw_body.len() < len {
            let n = read_more(stream, &mut raw_body, &mut tmp)?;
            if n == 0 {
                return Err(MihomoError::Decode(format!(
                    "Content-Length 声明 {len} 字节，实际仅收到 {} 字节",
                    raw_body.len()
                )));
            }
        }
        raw_body.truncate(len);
        raw_body
    } else {
        // 无定界信息：读到连接关闭
        loop {
            let n = read_more(stream, &mut raw_body, &mut tmp)?;
            if n == 0 {
                break;
            }
        }
        raw_body
    };

    Ok(HttpResponse { status, body })
}

/// 解析 chunked 响应体；数据不完整返回 `Ok(None)`，格式错误返回 `Err`。
fn decode_chunked(data: &[u8]) -> Result<Option<Vec<u8>>, MihomoError> {
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel) = find_subslice(&data[pos..], b"\r\n") else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&data[pos..pos + rel])
            .map_err(|e| MihomoError::Decode(format!("chunk 大小行不是合法 ASCII: {e}")))?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| MihomoError::Decode(format!("chunk 大小不合法: {line:?}")))?;
        pos += rel + 2;
        if size == 0 {
            // 末块之后：可选的 trailer 行，最终以空行结束
            loop {
                if pos + 2 > data.len() {
                    return Ok(None);
                }
                if &data[pos..pos + 2] == b"\r\n" {
                    return Ok(Some(out));
                }
                let Some(trailer_rel) = find_subslice(&data[pos..], b"\r\n") else {
                    return Ok(None);
                };
                pos += trailer_rel + 2;
            }
        }
        if data.len() < pos + size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size;
        if &data[pos..pos + 2] != b"\r\n" {
            return Err(MihomoError::Decode(
                "chunk 数据后缺少 CRLF 终止符".to_string(),
            ));
        }
        pos += 2;
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! 测试用本地 mock HTTP server（真实 TCP 端口，`127.0.0.1:0`）。
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    #[derive(Debug, Clone)]
    pub struct RecordedRequest {
        pub method: String,
        /// 路径 + query（请求行原样）。
        pub target: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl RecordedRequest {
        pub fn header(&self, name: &str) -> Option<&str> {
            let wanted = name.to_ascii_lowercase();
            self.headers
                .iter()
                .find(|(k, _)| k.to_ascii_lowercase() == wanted)
                .map(|(_, v)| v.as_str())
        }
    }

    #[derive(Debug, Clone)]
    pub enum MockReply {
        /// 原样写回的完整响应字节。
        Raw(Vec<u8>),
        /// 睡一会儿不应答（用于触发客户端读超时）；醒来后按 stop 标志提前结束。
        Hang,
    }

    impl MockReply {
        pub fn json(status: u16, body: &str) -> Self {
            let raw = format!(
                "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                status_text(status),
                body.as_bytes().len()
            );
            MockReply::Raw(raw.into_bytes())
        }

        pub fn status(status: u16) -> Self {
            let raw = format!(
                "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                status_text(status)
            );
            MockReply::Raw(raw.into_bytes())
        }

        pub fn chunked_json(status: u16, chunks: &[&str]) -> Self {
            let mut raw = format!(
                "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                status_text(status)
            )
            .into_bytes();
            for chunk in chunks {
                raw.extend_from_slice(format!("{:X}\r\n", chunk.as_bytes().len()).as_bytes());
                raw.extend_from_slice(chunk.as_bytes());
                raw.extend_from_slice(b"\r\n");
            }
            raw.extend_from_slice(b"0\r\n\r\n");
            MockReply::Raw(raw)
        }

        pub fn raw(raw: impl AsRef<[u8]>) -> Self {
            MockReply::Raw(raw.as_ref().to_vec())
        }
    }

    fn status_text(status: u16) -> &'static str {
        match status {
            200 => "OK",
            204 => "No Content",
            401 => "Unauthorized",
            404 => "Not Found",
            408 => "Request Timeout",
            500 => "Internal Server Error",
            504 => "Gateway Timeout",
            _ => "Status",
        }
    }

    pub struct MockServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        join: Option<JoinHandle<()>>,
    }

    impl MockServer {
        /// 在 `127.0.0.1:0` 起一个 mock server，每个请求调用 `handler` 决定应答。
        pub fn start<F>(handler: F) -> Self
        where
            F: Fn(&RecordedRequest) -> MockReply + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 mock 端口失败");
            let addr = listener.local_addr().unwrap();
            Self::start_with_listener(listener, addr, handler)
        }

        fn start_with_listener<F>(listener: TcpListener, addr: SocketAddr, handler: F) -> Self
        where
            F: Fn(&RecordedRequest) -> MockReply + Send + Sync + 'static,
        {
            listener.set_nonblocking(true).expect("设置 nonblocking 失败");
            let stop = Arc::new(AtomicBool::new(false));
            let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
            let stop_clone = stop.clone();
            let requests_clone = requests.clone();
            let join = thread::spawn(move || {
                while !stop_clone.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            handle_conn(stream, &handler, &requests_clone, &stop_clone);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(3));
                        }
                        Err(_) => thread::sleep(Duration::from_millis(3)),
                    }
                }
            });
            Self {
                addr,
                stop,
                requests,
                join: Some(join),
            }
        }

        pub fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        pub fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }

        pub fn stop(&mut self) {
            if let Some(join) = self.join.take() {
                self.stop.store(true, Ordering::Relaxed);
                let _ = join.join();
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn handle_conn<F>(
        mut stream: TcpStream,
        handler: &F,
        requests: &Arc<Mutex<Vec<RecordedRequest>>>,
        stop: &Arc<AtomicBool>,
    ) where
        F: Fn(&RecordedRequest) -> MockReply,
    {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(1000)));

        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => return,
            }
            if buf.len() > 256 * 1024 {
                return;
            }
        };

        let header_text = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_string();
                let value = v.trim().to_string();
                if key.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((key, value));
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_length {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        body.truncate(content_length);

        let request = RecordedRequest {
            method,
            target,
            headers,
            body,
        };
        requests.lock().unwrap().push(request.clone());

        match handler(&request) {
            MockReply::Raw(raw) => {
                let _ = stream.write_all(&raw);
                let _ = stream.flush();
            }
            MockReply::Hang => {
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn client(server: &MockServer, secret: &str, timeout_ms: u64) -> MihomoClient {
        MihomoClient::new(
            &server.base_url(),
            secret,
            Duration::from_millis(timeout_ms),
        )
    }

    #[test]
    fn percent_encode_keeps_unreserved_and_encodes_utf8() {
        assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
        assert_eq!(percent_encode("香港"), "%E9%A6%99%E6%B8%AF");
        assert_eq!(percent_encode("a b/c?d=e&f|g"), "a%20b%2Fc%3Fd%3De%26f%7Cg");
        // 国旗 emoji：🇭🇰 = U+1F1ED U+1F1F0 → F0 9F 87 AD F0 9F 87 B0
        assert_eq!(
            percent_encode("🇭🇰"),
            "%F0%9F%87%AD%F0%9F%87%B0"
        );
        assert_eq!(percent_encode(""), "");
    }

    #[test]
    fn is_concrete_node_type_distinguishes_groups_and_builtins() {
        for kind in [
            "",
            "Selector",
            "select",
            "URLTest",
            "Fallback",
            "LoadBalance",
            "Relay",
            "Smart",
            "Direct",
            "DIRECT",
            "Reject",
            "Reject-Drop",
            "Pass",
            "Compatible",
        ] {
            assert!(!is_concrete_node_type(kind), "{kind} 不应视为具体节点");
        }
        for kind in [
            "Trojan",
            "Shadowsocks",
            "Vmess",
            "Vless",
            "Hysteria2",
            "WireGuard",
            "Socks5",
            "Http",
            "Snell",
            "Tuic",
        ] {
            assert!(is_concrete_node_type(kind), "{kind} 应视为具体节点");
        }
    }

    #[test]
    fn parse_base_url_handles_defaults_and_path_prefix() {
        let parsed = parse_base_url("http://127.0.0.1:9097").unwrap();
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 9097);
        assert_eq!(parsed.authority, "127.0.0.1:9097");
        assert_eq!(parsed.base_path, "");
        assert_eq!(join_path(&parsed.base_path, "/proxies"), "/proxies");

        let parsed = parse_base_url("http://example.local/").unwrap();
        assert_eq!(parsed.host, "example.local");
        assert_eq!(parsed.port, 80);
        assert_eq!(parsed.base_path, "");

        let parsed = parse_base_url("http://127.0.0.1:9097/api/").unwrap();
        assert_eq!(parsed.base_path, "/api");
        assert_eq!(join_path(&parsed.base_path, "/proxies"), "/api/proxies");

        let parsed = parse_base_url("http://[::1]:9097").unwrap();
        assert_eq!(parsed.host, "::1");
        assert_eq!(parsed.port, 9097);

        assert!(matches!(
            parse_base_url("https://127.0.0.1:9097"),
            Err(MihomoError::InvalidUrl(_))
        ));
        assert!(matches!(
            parse_base_url("127.0.0.1:9097"),
            Err(MihomoError::InvalidUrl(_))
        ));
        assert!(matches!(
            parse_base_url("http://127.0.0.1:notaport"),
            Err(MihomoError::InvalidUrl(_))
        ));
    }

    #[test]
    fn group_parses_now_and_all_and_sends_bearer() {
        let server = MockServer::start(|_req| {
            MockReply::json(
                200,
                r#"{"name":"节点选择","type":"Selector","now":"🇭🇰 香港 01","all":["🇭🇰 香港 01","自动选择","DIRECT"]}"#,
            )
        });
        let client = client(&server, "s3cr3t", 1000);
        let info = client.group("节点选择").unwrap();
        assert_eq!(info.name, "节点选择");
        assert_eq!(info.kind, "Selector");
        assert_eq!(info.now, "🇭🇰 香港 01");
        assert_eq!(info.all, vec!["🇭🇰 香港 01", "自动选择", "DIRECT"]);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "GET");
        assert_eq!(req.target, "/proxies/%E8%8A%82%E7%82%B9%E9%80%89%E6%8B%A9");
        assert_eq!(req.header("Authorization"), Some("Bearer s3cr3t"));
    }

    #[test]
    fn empty_secret_omits_authorization_header() {
        let server = MockServer::start(|_req| MockReply::json(200, r#"{"type":"Selector","now":"","all":[]}"#));
        let client = client(&server, "", 1000);
        let info = client.group("节点选择").unwrap();
        assert_eq!(info.now, "");
        assert_eq!(info.all, Vec::<String>::new());
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].header("Authorization"), None);
    }

    #[test]
    fn group_missing_now_and_all_defaults_empty() {
        let server = MockServer::start(|_req| MockReply::json(200, r#"{"name":"x","type":"Selector"}"#));
        let client = client(&server, "s", 1000);
        let info = client.group("x").unwrap();
        assert_eq!(info.now, "");
        assert!(info.all.is_empty());
    }

    #[test]
    fn proxies_all_parses_types_and_members() {
        let server = MockServer::start(|_req| {
            MockReply::json(
                200,
                r#"{
                    "proxies": {
                        "节点选择": {"type": "Selector", "now": "🇭🇰 香港 01", "all": ["🇭🇰 香港 01", "自动选择"]},
                        "自动选择": {"type": "URLTest", "now": "🇭🇰 香港 01", "all": ["🇭🇰 香港 01"]},
                        "🇭🇰 香港 01": {"type": "Trojan", "alive": true},
                        "DIRECT": {"type": "Direct"}
                    }
                }"#,
            )
        });
        let client = client(&server, "s", 1000);
        let all = client.proxies_all().unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all["节点选择"].kind, "Selector");
        assert_eq!(all["节点选择"].now.as_deref(), Some("🇭🇰 香港 01"));
        assert_eq!(all["节点选择"].all, vec!["🇭🇰 香港 01", "自动选择"]);
        assert_eq!(all["自动选择"].kind, "URLTest");
        assert_eq!(all["🇭🇰 香港 01"].kind, "Trojan");
        assert_eq!(all["🇭🇰 香港 01"].now, None);
        assert_eq!(all["DIRECT"].kind, "Direct");
        assert!(all["DIRECT"].all.is_empty());

        let reqs = server.requests();
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].target, "/proxies");
    }

    #[test]
    fn proxies_all_missing_object_is_decode_error() {
        let server = MockServer::start(|_req| MockReply::json(200, r#"{"hello": 1}"#));
        let client = client(&server, "s", 1000);
        assert!(matches!(client.proxies_all(), Err(MihomoError::Decode(_))));
    }

    #[test]
    fn delay_builds_encoded_url_and_parses_ms() {
        let server = MockServer::start(|_req| MockReply::json(200, r#"{"delay": 42}"#));
        let client = client(&server, "tok", 1000);
        let node = "🇭🇰 香港 01 | 倍率 2.0";
        let test_url = "http://cp.cloudflare.com/generate_204";
        let ms = client.delay(node, test_url, 5000).unwrap();
        assert_eq!(ms, 42);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "GET");
        let expected_target = format!(
            "/proxies/{}/delay?url={}&timeout=5000",
            percent_encode(node),
            percent_encode(test_url)
        );
        assert_eq!(req.target, expected_target);
        // 原始请求行里不允许出现未编码的空格/竖线/非 ASCII
        assert!(!req.target.contains(' '));
        assert!(!req.target.contains('|'));
        assert!(req.target.is_ascii());
        assert!(req
            .target
            .starts_with("/proxies/%F0%9F%87%AD%F0%9F%87%B0%20%E9%A6%99%E6%B8%AF%2001%20%7C%20%E5%80%8D%E7%8E%87%202.0/delay?url=http%3A%2F%2Fcp.cloudflare.com%2Fgenerate_204&timeout=5000"));
        assert_eq!(req.header("Authorization"), Some("Bearer tok"));
    }

    #[test]
    fn delay_failure_status_maps_to_http_status() {
        let server = MockServer::start(|_req| {
            MockReply::json(504, r#"{"message":"Timeout"}"#)
        });
        let client = client(&server, "s", 1000);
        assert_eq!(
            client.delay("香港 01", "http://cp.cloudflare.com/generate_204", 5000),
            Err(MihomoError::HttpStatus(504))
        );
    }

    #[test]
    fn delay_bad_json_is_decode_error() {
        let server = MockServer::start(|_req| MockReply::json(200, r#"{"not_delay": 1}"#));
        let client = client(&server, "s", 1000);
        assert!(matches!(
            client.delay("n", "http://x/", 100),
            Err(MihomoError::Decode(_))
        ));
    }

    #[test]
    fn unauthorized_401_maps_to_unauthorized() {
        let server = MockServer::start(|_req| MockReply::status(401));
        let client = client(&server, "wrong-secret", 1000);
        assert_eq!(client.group("节点选择"), Err(MihomoError::Unauthorized));
        assert_eq!(client.proxies_all(), Err(MihomoError::Unauthorized));
        assert_eq!(
            client.delay("n", "http://x/", 100),
            Err(MihomoError::Unauthorized)
        );
        assert_eq!(client.select("节点选择", "n"), Err(MihomoError::Unauthorized));
    }

    #[test]
    fn non_200_statuses_map_to_http_status() {
        let server = MockServer::start(|req| match req.target.as_str() {
            "/proxies/missing" => MockReply::status(404),
            _ => MockReply::status(500),
        });
        let client = client(&server, "s", 1000);
        assert_eq!(
            client.group("missing"),
            Err(MihomoError::HttpStatus(404))
        );
        assert_eq!(client.proxies_all(), Err(MihomoError::HttpStatus(500)));
    }

    #[test]
    fn read_timeout_maps_to_timeout() {
        let server = MockServer::start(|_req| MockReply::Hang);
        let client = client(&server, "s", 120);
        let started = std::time::Instant::now();
        let result = client.group("节点选择");
        assert_eq!(result, Err(MihomoError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn connection_refused_maps_to_connect_error() {
        // 拿一个空闲端口后立刻释放，向它连接必然被拒
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let client = MihomoClient::new(
            &format!("http://{addr}"),
            "s",
            Duration::from_millis(3000),
        );
        match client.group("节点选择") {
            Err(MihomoError::Connect(msg)) => {
                assert!(msg.contains("拒绝") || msg.to_lowercase().contains("refused"), "{msg}");
            }
            other => panic!("应返回 Connect 错误，实际 {other:?}"),
        }
    }

    #[test]
    fn select_sends_put_with_bearer_and_json_body() {
        let server = MockServer::start(|_req| MockReply::status(204));
        let client = client(&server, "topsecret", 1000);
        let node = "🇭🇰 香港 01 | 倍率 2.0";
        client.select("节点选择", node).unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "PUT");
        assert_eq!(req.target, "/proxies/%E8%8A%82%E7%82%B9%E9%80%89%E6%8B%A9");
        assert_eq!(req.header("Authorization"), Some("Bearer topsecret"));
        assert_eq!(
            req.header("Content-Type"),
            Some("application/json")
        );
        assert_eq!(
            req.header("Content-Length"),
            Some(req.body.len().to_string().as_str())
        );
        let parsed: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(parsed, serde_json::json!({"name": node}));
    }

    #[test]
    fn chunked_response_is_decoded() {
        let server = MockServer::start(|_req| {
            MockReply::chunked_json(
                200,
                &[
                    r#"{"type":"Selector","#,
                    r#""now":"🇸🇬 新加坡 01","#,
                    r#""all":["🇸🇬 新加坡 01","DIRECT"]}"#,
                ],
            )
        });
        let client = client(&server, "s", 1000);
        let info = client.group("节点选择").unwrap();
        assert_eq!(info.kind, "Selector");
        assert_eq!(info.now, "🇸🇬 新加坡 01");
        assert_eq!(info.all, vec!["🇸🇬 新加坡 01", "DIRECT"]);
    }

    #[test]
    fn chunked_with_extensions_and_trailers_is_decoded() {
        let raw = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n",
            "5;ext=1\r\n{\"del\r\n",
            "8\r\nay\": 77}\r\n",
            "0\r\n",
            "X-Trailer: yes\r\n",
            "\r\n"
        );
        let body_start = raw.find("\r\n\r\n").unwrap() + 4;
        let decoded = decode_chunked(&raw.as_bytes()[body_start..]).unwrap();
        assert_eq!(decoded.as_deref(), Some(&b"{\"delay\": 77}"[..]));

        let server = MockServer::start(move |_req| MockReply::raw(raw));
        let client = client(&server, "s", 1000);
        assert_eq!(client.delay("n", "http://x/", 100), Ok(77));
    }

    #[test]
    fn response_without_content_length_reads_to_eof() {
        let raw = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"delay\": 9}";
        let server = MockServer::start(move |_req| MockReply::raw(raw));
        let client = client(&server, "s", 1000);
        assert_eq!(client.delay("n", "http://x/", 100), Ok(9));
    }

    #[test]
    fn connect_refused_does_not_panic_with_empty_base_url() {
        let client = MihomoClient::new("", "s", Duration::from_millis(200));
        assert!(matches!(client.proxies_all(), Err(MihomoError::InvalidUrl(_))));
    }
}
