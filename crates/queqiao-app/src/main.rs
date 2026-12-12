//! queqiao-app —— 鹊桥桌面客户端（Tauri 2 壳）。
//!
//! 架构：**桥作为独立子进程编排**（与 MCP 进程隔离同哲学）——桥崩溃不拖垮 UI，
//! 桥的自动更新/编排逻辑零改动；壳负责窗口 UI（设置复用桥的 3100 控制台）、
//! 桥进程管理（启动/停止/日志流/崩溃检测）、系统托盘。
//!
//! 桥定位顺序：`QUEQIAO_BRIDGE_EXE` 环境变量（开发态指向 target/release）→
//! 安装包 resource 目录（binaries/）→ exe 同目录。
//!
//! 授权边界：客户端不加载 SnowLuma 专有组件（获批排除项），仅编排官方发行包
//! 的 node 进程（"与 Node.js 一同部署到客户端目录"的获批形态）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::sync::Mutex;

use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager};

#[derive(Default)]
struct BridgeState {
    child: Mutex<Option<Child>>,
    /// 桥 exe 路径（None = 未找到，UI 显示引导）。
    path: Mutex<Option<std::path::PathBuf>>,
    /// 安装目录（桥的工作目录 = 它的 home：config.json/state 都在这里）。
    home: std::path::PathBuf,
    /// 桥 stdout/stderr 的近期行（环形，老→新）。事件没有回放：桥在页面注册
    /// 监听之前打的行（启动期最初一两秒）没人接，页面加载后从这里补拉。
    recent_lines: Mutex<std::collections::VecDeque<String>>,
    /// 本次客户端运行期间最近一次桥进程自行退出的状态。
    last_exit: Mutex<Option<std::process::ExitStatus>>,
}

/// 桥输出缓冲上限（与 UI 日志区的行数上限一致）。
const BRIDGE_LINE_BUFFER: usize = 500;

/// 读升级脚本留下的一次性桥自启标记（state/bridge-autostart）。
/// Some(true/false) = 按升级前状态决定是否拉桥（读后即删）；None = 正常
/// 启动无标记（默认拉桥）。
fn take_bridge_autostart_flag(home: &std::path::Path) -> Option<bool> {
    let marker = home.join("state").join("bridge-autostart");
    let flag = std::fs::read_to_string(&marker)
        .ok()
        .map(|s| s.trim() == "true");
    if flag.is_some() {
        let _ = std::fs::remove_file(&marker);
    }
    flag
}

/// 桥主循环探活：GET /api/health（TcpStream 手写——客户端不引 HTTP 依赖；
/// Connection: close 下 axum 关连接，读到 EOF 即完整响应）。返回
/// (mainLoopAlive, inFlight 秒)；None = 端口不通（进程死）。200 但非 JSON
/// （升级期旧版桥的 "ok" 文本）回落 (true, None) 保持 TCP 探活语义，防
/// 新客户端+旧桥误告警。
fn http_health_probe(port: u16) -> Option<(bool, Option<u64>)> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok()?;
    let req =
        format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut buf = String::new();
    s.read_to_string(&mut buf).ok()?;
    if !buf.starts_with("HTTP/") || !buf.split_once("\r\n")?.1.starts_with("200") {
        return None;
    }
    let body = buf.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    let v = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) => v,
        Err(_) => return Some((true, None)),
    };
    let alive = v.get("mainLoopAlive").and_then(|x| x.as_bool())?;
    let busy = v
        .get("inFlight")
        .and_then(|f| f.get("elapsedSec"))
        .and_then(|x| x.as_u64());
    Some((alive, busy))
}

/// 看门狗的桥健康判定（纯函数）：心跳在=活；心跳停但在忙一段（投递/
/// 下载，且未超 5 分钟）=忙不告警（慢投递是新会话链的正常上限）；心跳停
/// 且无在忙段（或忙超 5 分钟）=死。
fn judge_health(probe: Option<(bool, Option<u64>)>) -> bool {
    match probe {
        None => false,
        Some((true, _)) => true,
        Some((false, Some(elapsed))) if elapsed < 300 => true,
        Some((false, _)) => false,
    }
}

fn bridge_healthy(port: u16) -> bool {
    judge_health(http_health_probe(port))
}

/// 看门狗驱动（Node watchdog.mjs 的客户端形态）：30s 一轮探测三件套——
/// bridge=/api/health 的 mainLoopAlive（2026-10-31 卡死事故：主循环停摆时
/// serve 任务还活着，TCP 探活必然误报健康），dsh/snowluma 复用进程探测。
/// 告警**直发 OneBot HTTP 私聊管理员，不经桥本身**——桥挂了告警才发得出。
/// 重启动作不接管（SnowLuma 授权边界、DSH 形态多样，告警先行的最小可用）。
fn start_watchdog(home: std::path::PathBuf) {
    std::thread::spawn(move || {
        let mut state = queqiao_core::watchdog::WatchdogState::default();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            // config 读取（ownerQQ/snowluma httpUrl+token/consolePort）。
            let (mut owner, mut http, mut token, mut port) =
                (None, String::new(), String::new(), 3100u16);
            if let Ok(raw) = std::fs::read_to_string(home.join("config.json"))
                && let Ok(v) =
                    serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
            {
                owner = v.get("ownerQQ").and_then(|x| x.as_i64());
                if let Some(sl) = v.get("snowluma").and_then(|x| x.as_object()) {
                    http = sl
                        .get("httpUrl")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .into();
                    token = sl
                        .get("accessToken")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .into();
                }
                if let Some(p) = v.get("consolePort").and_then(|x| x.as_u64()) {
                    port = p as u16;
                }
            }
            let bridge_alive = bridge_healthy(port);
            let (dsh, snowluma, _) = probe_components("");
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let actions = queqiao_core::watchdog::evaluate(
                &mut state,
                [bridge_alive, dsh, snowluma],
                now,
                false,
            );
            for a in actions {
                let text = match &a {
                    queqiao_core::watchdog::WatchdogAction::Alert { target, detail } => {
                        format!("[看门狗] {target} 故障：{detail}")
                    }
                    queqiao_core::watchdog::WatchdogAction::Recovered { target } => {
                        format!("[看门狗] {target} 已恢复")
                    }
                    queqiao_core::watchdog::WatchdogAction::Restart { .. } => continue,
                };
                println!("[watchdog] {text}");
                // 直发管理员私聊（不经桥）。无 ownerQQ/token 配置则只打日志。
                if let Some(qq) = owner
                    && !http.is_empty()
                    && !token.is_empty()
                {
                    let client = queqiao_onebot::client::OneBotHttpClient::new(&http, &token, 5000);
                    let msg =
                        queqiao_onebot::segment::message(&[queqiao_onebot::segment::text(&text)]);
                    if let Err(e) = client.send_private_msg(qq as u64, &msg) {
                        println!("[watchdog] 告警发送失败：{e}");
                    }
                }
            }
        }
    });
}

fn find_bridge(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("QUEQIAO_BRIDGE_EXE")
        && std::path::Path::new(&p).exists()
    {
        return Some(p.into());
    }
    // 安装态：resource 目录的 binaries/。
    if let Ok(res) = app.path().resource_dir() {
        let candidate = res.join("binaries").join("queqiao.exe");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    // 便携态：exe 同目录。
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join("queqiao.exe");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

impl BridgeState {
    fn running(&self) -> bool {
        self.child
            .lock()
            .ok()
            .and_then(|mut c| {
                c.as_mut()
                    .map(|p| p.try_wait().map(|w| w.is_none()).unwrap_or(false))
            })
            .unwrap_or(false)
    }

    fn spawn(&self, app: &tauri::AppHandle) -> Result<(), String> {
        if self.running() {
            return Ok(());
        }
        let path = self
            .path
            .lock()
            .ok()
            .and_then(|p| p.clone())
            .ok_or_else(|| {
                "未找到 queqiao.exe（QUEQIAO_BRIDGE_EXE / 安装目录 / exe 同目录）".to_owned()
            })?;
        let mut child = Command::new(&path)
            .current_dir(&self.home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(0x0800_0000)
            .spawn()
            .map_err(|e| format!("启动桥失败：{e}"))?;
        // stdout/stderr 逐行读 → 近期缓冲 + 前端日志流。
        if let Some(out) = child.stdout.take() {
            let app = app.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    push_bridge_line(&app, line);
                }
            });
        }
        if let Some(err) = child.stderr.take() {
            let app = app.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    push_bridge_line(&app, format!("[stderr] {line}"));
                }
            });
        }
        let pid = child.id();
        *self.child.lock().map_err(|e| e.to_string())? = Some(child);
        let _ = app.emit("bridge-state", serde_json::json!({ "running": true }));
        watch_bridge_exit(app.clone(), pid);
        Ok(())
    }

    fn stop(&self) -> Result<bool, String> {
        let mut guard = self.child.lock().map_err(|e| e.to_string())?;
        match guard.as_mut() {
            Some(p) => {
                let killed = p.kill().is_ok();
                let _ = p.wait();
                *guard = None;
                Ok(killed)
            }
            None => Ok(false),
        }
    }
}

/// 桥的一行输出：进近期缓冲，并发事件。
fn push_bridge_line(app: &tauri::AppHandle, line: String) {
    {
        let state = app.state::<BridgeState>();
        if let Ok(mut buf) = state.recent_lines.lock() {
            push_recent_line(&mut buf, line.clone());
        }
    }
    let _ = app.emit("bridge-log", line);
}

/// 环形追加：超过上限丢最老的。
fn push_recent_line(buf: &mut std::collections::VecDeque<String>, line: String) {
    if buf.len() >= BRIDGE_LINE_BUFFER {
        buf.pop_front();
    }
    buf.push_back(line);
}

/// 桥退出监视：只报「进程自己结束」（panic / 自行退出），带退出码发
/// `bridge-exit`。没有它，崩溃与手动停止、从未启动在界面上都是「已停止」——
/// 而桥崩在启动期时控制台接口根本没起来，界面连原因都拉不到（2026-12-11
/// 真机：连崩四次，面板只剩「日志回放失败：Failed to fetch」）。
fn watch_bridge_exit(app: tauri::AppHandle, pid: u32) {
    std::thread::spawn(move || {
        let state = app.state::<BridgeState>();
        let poll = std::time::Duration::from_millis(500);
        let Some(status) = wait_bridge_exit(&state.child, pid, poll) else {
            return;
        };
        if let Ok(mut last) = state.last_exit.lock() {
            *last = Some(status);
        }
        let _ = app.emit("bridge-exit", serde_json::json!({ "code": status.code() }));
    });
}

/// 轮询到本次拉起的桥进程自己结束为止，返回它的退出状态并把它从槽位摘走。
/// 槽里已不是这个进程（被 `stop` 摘走 / 换成新桥）则返回 None——那不是它的
/// 退出，不报；`try_wait` 出错同样不报、不动槽。
fn wait_bridge_exit(
    slot: &Mutex<Option<Child>>,
    pid: u32,
    poll: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    loop {
        let exited = {
            let mut guard = slot.lock().ok()?;
            match guard.as_mut() {
                Some(p) if p.id() == pid => match p.try_wait() {
                    Ok(Some(status)) => {
                        *guard = None;
                        Some(status)
                    }
                    Ok(None) => None,
                    Err(_) => return None,
                },
                _ => return None,
            }
        };
        if exited.is_some() {
            return exited;
        }
        std::thread::sleep(poll);
    }
}

/// 桥离线时的日志尾部：直读 `state/bridge.log`。桥一崩，`/api/logs/tail` 就拉
/// 不到了，而 panic 原因恰恰只落在这个文件里。形状与桥端一致：时间序（老→新）
/// 的末尾 n 行、跳过空行，供 UI 离线回放。
#[tauri::command]
async fn bridge_log_tail(
    state: tauri::State<'_, BridgeState>,
    n: Option<usize>,
) -> Result<Vec<String>, String> {
    let path = state.home.join("state").join("bridge.log");
    tauri::async_runtime::spawn_blocking(move || tail_lines(&path, n.unwrap_or(150)))
        .await
        .map_err(|e| e.to_string())?
}

/// 页面加载时补拉：桥的近期输出与最近一次自行退出的退出码。桥在页面注册
/// 监听之前就崩溃退出的那类启动失败（配置读不出来即退、端口绑定失败），事件
/// 流没人接；而原因恰恰只在 stdout/stderr 里（那时文件日志都还没初始化）。
/// `lines` 老→新；`lastExit` 为 null 表示本次运行期间桥没有自行退出过。
#[tauri::command]
fn bridge_session_log(state: tauri::State<'_, BridgeState>) -> serde_json::Value {
    let lines: Vec<String> = state
        .recent_lines
        .lock()
        .map(|buf| buf.iter().cloned().collect())
        .unwrap_or_default();
    let last_exit = state
        .last_exit
        .lock()
        .ok()
        .and_then(|last| (*last).map(|s| s.code()));
    serde_json::json!({
        "lines": lines,
        "lastExit": last_exit.map(|code| serde_json::json!({ "code": code })),
    })
}

/// 文件末尾 n 行（与桥端 `/api/logs/tail` 同序同口径，n 封顶 1000）。字节读 +
/// 有损解码：崩溃时截断的多字节字符不该让整个尾部读不出来。
fn tail_lines(path: &std::path::Path, n: usize) -> Result<Vec<String>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读 {} 失败：{e}", path.display()))?;
    Ok(tail_of_text(&String::from_utf8_lossy(&bytes), n))
}

fn tail_of_text(text: &str, n: usize) -> Vec<String> {
    let mut tail: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    let skip = tail.len().saturating_sub(n.clamp(1, 1000));
    tail.drain(..skip);
    tail.into_iter().map(str::to_owned).collect()
}

#[tauri::command]
fn bridge_status(state: tauri::State<'_, BridgeState>) -> serde_json::Value {
    serde_json::json!({
        "running": state.running(),
        "path": state.path.lock().ok().and_then(|p| p.clone()).map(|p| p.display().to_string()),
    })
}

/// 客户端自身版本（顶栏常显用——不依赖桥在线；桥与客户端同版本发布）。
#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

// ── 三件套编排：DSH → SnowLuma → 桥 ─────────────────────────────────────────
//
// SnowLuma 只探测、不启停（Node 版 mcp-host-server.js 2026-09-20 的裁决：
// EULA §5.4 把"通过自动化脚本部署"专有组件列入须书面授权范围，程序化拉起
// 落在射程内——不变量 L6"只探测、不部署"）。未运行时给可操作的提示
// （打开目录请用户双击 launcher.bat）。DSH 与桥是自有/无限制软件，可代劳。

/// 桥 config 的 snowluma 段（homeDir/httpUrl——探测与提示用）。
fn snowluma_cfg(home: &std::path::Path) -> (String, String) {
    let mut dir = String::new();
    let mut http = String::new();
    if let Ok(raw) = std::fs::read_to_string(home.join("config.json"))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
        && let Some(sl) = v.get("snowluma").and_then(|s| s.as_object())
    {
        dir = sl
            .get("homeDir")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .into();
        http = sl
            .get("httpUrl")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .into();
    }
    (dir, http)
}

/// httpUrl 未配置时的 OneBot 探测回落：与桥 discover 同源——SnowLuma
/// per-account 配置（config/onebot_<uin>.json）里的 http 端点。安装脚本只写
/// homeDir、桥也不回写 httpUrl，缺位时按显式键探测恒假阴（2026-10-24 真机：
/// OneBot 明明监听 3000，卡片恒显"未就绪"、一键启动空等 5 分钟超时）。
fn fallback_http_urls(snowluma_dir: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let Ok(entries) = std::fs::read_dir(std::path::Path::new(snowluma_dir).join("config")) else {
        return urls;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(uin) = queqiao_onebot::conn::account_file_uin(&name) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if let Some(http) =
            queqiao_onebot::conn::parse_account_config(uin, &text).and_then(|a| a.http)
        {
            urls.push(format!("http://{}:{}", http.host, http.port));
        }
    }
    urls.sort();
    urls
}

/// 一条 PowerShell 查三态：DSH 进程 / SnowLuma 进程 / queqiao.exe 进程。
/// 输出 "dsh|snowluma|bridge"（True/False）。
/// PowerShell 探测调用（带超时 + kill）：开机初期 WMI 可能长时间不响应，
/// 无界的 `output()` 会把 spawn_blocking 卡死、UI tick 轮询链挂断——
/// 界面停在启动时的占位再也不刷新（2026-10-31 真机踩过）。超时 kill
/// 子进程（不留积压），返回 None 按全 unknown 处理。
fn run_powershell_with_timeout(script: &str, secs: u64) -> Option<String> {
    use std::process::Stdio;
    let mut child = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
    // 脚本不读 stdin；stdout 已 piped，wait_with_output 收满。
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn probe_components(snowluma_dir: &str) -> (bool, bool, bool) {
    let esc = snowluma_dir.replace('\'', "''");
    let script = format!(
        "$procs = Get-CimInstance Win32_Process -ErrorAction SilentlyContinue; \
         $d = [bool]($procs | Where-Object {{ $_.Name -match '^DeepSeek' -or ($_.CommandLine -and $_.CommandLine -match 'dsh.*bin\\.js +web') }}); \
         $s = [bool]($procs | Where-Object {{ $_.CommandLine -and $_.Name -ne 'powershell.exe' -and $_.CommandLine -like '*{esc}*' }}); \
         $b = [bool]($procs | Where-Object {{ $_.Name -eq 'queqiao.exe' }}); \
         \"$d|$s|$b\""
    );
    let text = match run_powershell_with_timeout(&script, 5) {
        Some(t) => t,
        None => return (false, false, false),
    };
    parse_probe_output(&text, snowluma_dir)
}

/// 解析探测脚本的 `dsh|snowluma|bridge` 输出。homeDir 未配置时 `-like '**'`
/// 会匹配一切进程，SnowLuma 列不可信、恒判未运行——但那一列仍须消费掉：曾写成
/// `!dir.is_empty() && it.next()`，`&&` 短路跳过了 `it.next()`，桥那一列错位读到
/// SnowLuma 的 True，homeDir 为空时桥卡片恒显「启动中」、永远到不了「已停止」
///（2026-12-12 真机验证暴露）。
fn parse_probe_output(text: &str, snowluma_dir: &str) -> (bool, bool, bool) {
    let mut it = text.split('|').map(|t| t.trim() == "True");
    let dsh = it.next().unwrap_or(false);
    let snowluma_proc = it.next().unwrap_or(false);
    let snowluma = !snowluma_dir.trim().is_empty() && snowluma_proc;
    (dsh, snowluma, it.next().unwrap_or(false))
}

/// httpUrl → 探测地址列表。IP 字面量直用；主机名（如 localhost）交给系统
/// 解析——SocketAddr 只认 IP 字面量，`http://localhost:3000` 直接 parse 恒失败。
fn probe_addrs(http_url: &str) -> Vec<std::net::SocketAddr> {
    let url = http_url.trim_start_matches("http://").trim_end_matches('/');
    let Some((host, port)) = url.rsplit_once(':') else {
        return Vec::new();
    };
    let Ok(port) = port.parse::<u16>() else {
        return Vec::new();
    };
    if let Ok(addr) = format!("{host}:{port}").parse::<std::net::SocketAddr>() {
        return vec![addr];
    }
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .map(|it| it.collect())
        .unwrap_or_default()
}

/// SnowLuma 的 OneBot HTTP 口是否可达（桥 discover panic 的前置条件——
/// 一键启动必须等它就绪才起桥）。
fn http_url_alive(http_url: &str) -> bool {
    probe_addrs(http_url).iter().any(|addr| {
        std::net::TcpStream::connect_timeout(addr, std::time::Duration::from_millis(1200)).is_ok()
    })
}

/// 找 DSH 桌面版主程序（Electron 惯例装在 LOCALAPPDATA\Programs）。
fn find_dsh_exe() -> Option<std::path::PathBuf> {
    let programs = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").ok()?).join("Programs");
    let base = std::fs::read_dir(&programs).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().to_string();
        (name.starts_with("DeepSeek") && e.path().is_dir()).then_some(e.path())
    })?;
    // 主 exe：目录下最大的 DeepSeek*.exe（Electron 应用同目录常带卸载器等小 exe）。
    std::fs::read_dir(&base)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = p.file_name()?.to_string_lossy().to_string();
            let size = p.metadata().ok()?.len();
            (name.starts_with("DeepSeek") && name.ends_with(".exe")).then_some((p, size))
        })
        .max_by_key(|(_, size)| *size)
        .map(|(p, _)| p)
}

/// SnowLuma 卡片「运行中」判定（纯函数）：进程探测命中即真；homeDir
/// 未配置时进程判定恒假（-like '**' 会匹配一切进程，按未配置处理），
/// 回落用 OneBot HTTP 探活——有人应答必有进程在服务（2026-10-31 真机
/// 踩过：homeDir 空致卡片恒红「未运行」而 SnowLuma 实际在跑、启动链
/// 与桥均正常——纯显示层假阴）。
fn snowluma_running(dir: &str, proc_found: bool, http_alive: bool) -> bool {
    proc_found || (dir.trim().is_empty() && http_alive)
}

/// 组件三态查询。async + spawn_blocking：WMI 进程枚举在系统忙时可达秒级，
/// 同步命令占主线程会让 UI 周期性冻结（实测体感"时不时卡住"）。WMI
/// 卡死防护在 probe_components 内部（PowerShell 5s 超时 + kill）——
/// 开机初期 WMI 不响应不再挂断 UI 轮询链（2026-10-31 真机踩过）。
#[tauri::command]
async fn components_status(
    state: tauri::State<'_, BridgeState>,
) -> Result<serde_json::Value, String> {
    let home = state.home.clone();
    let child_running = state.running();
    let st = tauri::async_runtime::spawn_blocking(move || {
        let (dir, http) = snowluma_cfg(&home);
        let (dsh, snowluma, bridge_proc) = probe_components(&dir);
        // OneBot 探测目标：显式 httpUrl 优先（尊重用户选择）；未配置时回落
        // per-account 端点（桥 discover 同源）——不依赖安装脚本从不写入的键。
        let probe_urls: Vec<String> = if http.trim().is_empty() {
            fallback_http_urls(&dir)
        } else {
            vec![http]
        };
        let http_alive = probe_urls.iter().any(|u| http_url_alive(u));
        serde_json::json!({
            "dsh": dsh,
            "snowluma": snowluma_running(&dir, snowluma, http_alive),
            "snowlumaHttp": http_alive,
            "snowlumaDir": dir,
            "dshPath": find_dsh_exe().map(|p| p.display().to_string()),
            "bridgeProc": bridge_proc,
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    let mut st = st;
    // 桥：本壳 child 或系统进程任一在跑即运行（手动直跑 queqiao.exe 也算）。
    st["bridge"] = serde_json::json!(child_running || st["bridgeProc"].as_bool().unwrap_or(false));
    Ok(st)
}

/// 桥离线时设置页直读 config.json（数据源与桥 API 同一份文件；桥在线时
/// UI 走 API——本命令只在桥 fetch 失败后兜底，避免双路径常态并行）。
/// 「写」仍走桥 API：保存后 mtime 热更即时生效，且保持单写者。
#[tauri::command]
fn config_read_direct(state: tauri::State<'_, BridgeState>) -> Result<serde_json::Value, String> {
    read_config_json(&state.home)
}

/// config.json 直读（纯函数，command 的壳下测试用）。
fn read_config_json(home: &std::path::Path) -> Result<serde_json::Value, String> {
    let text = std::fs::read_to_string(home.join("config.json"))
        .map_err(|e| format!("读 config.json 失败：{e}"))?;
    serde_json::from_str(text.trim_start_matches('\u{FEFF}'))
        .map_err(|e| format!("config.json 非法 JSON：{e}"))
}

/// 控制台令牌直读：桥启用 API 鉴权后（consoleToken 自动生成），UI 的桥
/// fetch 须带 x-console-token——令牌源就是 config.json（与 queqiao-mcp 的
/// load_section 同源）。UI 首次加载与 401 失配时调用。
#[tauri::command]
fn console_token_read(state: tauri::State<'_, BridgeState>) -> Result<String, String> {
    let v = read_config_json(&state.home)?;
    Ok(v.get("consoleToken")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string())
}

/// 桥离线时人格下拉直读：roles/*.md 文件名 + current-role.json——返回
/// 形状与 GET /api/roles 完全一致（UI 降级路径无感）。
#[tauri::command]
fn roles_read_direct(state: tauri::State<'_, BridgeState>) -> Result<serde_json::Value, String> {
    read_roles_snapshot(&state.home)
}

/// 人格卡直读（纯函数；净化白名单与桥端 roles_list 同源）。
fn read_roles_snapshot(home: &std::path::Path) -> Result<serde_json::Value, String> {
    let mut cards: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(home.join("roles")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".md")
                && queqiao::role_card_store::sanitize_output_name(stem)
            {
                cards.push(stem.to_owned());
            }
        }
    }
    cards.sort();
    let current: serde_json::Value =
        std::fs::read_to_string(home.join("state").join("current-role.json"))
            .ok()
            .and_then(|raw| serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok())
            .unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({ "roles": cards, "current": current }))
}

#[tauri::command]
fn start_dsh() -> Result<String, String> {
    let exe = find_dsh_exe().ok_or_else(|| {
        "未找到 DeepSeek Harness（LOCALAPPDATA\\Programs\\DeepSeek*）——请手动启动 DSH".to_owned()
    })?;
    let name = exe.display().to_string();
    Command::new(&exe)
        .creation_flags(0x0800_0000) // DETACHED：DSH 独立运行，生命周期不随客户端
        .spawn()
        .map_err(|e| format!("启动 DSH 失败：{e}"))?;
    Ok(name)
}

/// 拉起已安装的 SnowLuma（A 档授权原文："通过脚本……在用户本地安装、启动和
/// 运行"——2026-09-20 L6 裁决的"不程序化启停"在'启动'这一点上已被书面授权
/// 覆盖；'停止'仍未授权，不做）。按官方随附方式：launcher.bat、带自身控制台
/// 窗口、不注入不修改。
#[tauri::command]
fn start_snowluma(state: tauri::State<'_, BridgeState>) -> Result<String, String> {
    let (dir, _) = snowluma_cfg(&state.home);
    if dir.is_empty() {
        return Err("config 未配置 snowluma.homeDir（设置页填写后重试）".to_owned());
    }
    let launcher = std::path::Path::new(&dir).join("launcher.bat");
    if !launcher.exists() {
        return Err(format!(
            "{} 下没有 launcher.bat——请确认该目录是 SnowLuma 发行包根（设置页 snowluma.homeDir）；发行包需自备，鹊桥不提供下载",
            dir
        ));
    }
    // 直接 spawn .bat：std 自动经 cmd 执行；无控制台的 GUI 父进程会为新进程
    // 分配控制台窗口——正是手动双击 launcher.bat 的官方形态（登录/输出都在
    // 这个窗口里）。不用 `cmd /c start`——无控制台父进程本就开新窗口，且
    // start 的窗口标题引号语义在参数数组里易歧义（实测踩过）。
    Command::new(&launcher)
        .current_dir(&dir)
        .spawn()
        .map_err(|e| format!("启动 SnowLuma 失败：{e}"))?;
    Ok(dir)
}

/// 打开 SnowLuma 所在目录（资源管理器）——不是启停，只是给用户可操作的提示。
#[tauri::command]
fn open_snowluma_dir(state: tauri::State<'_, BridgeState>) -> Result<(), String> {
    let (dir, _) = snowluma_cfg(&state.home);
    if dir.is_empty() {
        return Err("config 未配置 snowluma.homeDir".to_owned());
    }
    Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开目录失败：{e}"))
}

/// 系统目录选择对话框（WinForms FolderBrowserDialog，STA；install.ps1 同款）。
/// 返回 None = 用户取消。脚本首行把控制台输出切 UTF-8——回传的路径可能含
/// 中文（用户目录名），PS5.1 默认 GBK 会被 UTF-8 解码成乱码路径。
#[tauri::command]
async fn pick_folder(title: String) -> Result<Option<String>, String> {
    let script = format!(
        r#"[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false
Add-Type -AssemblyName System.Windows.Forms
$d = New-Object System.Windows.Forms.FolderBrowserDialog
$d.Description = '{}'
if ($d.ShowDialog() -eq 'OK') {{ Write-Output $d.SelectedPath }} else {{ Write-Output '' }}"#,
        title.replace('\'', "''")
    );
    // CREATE_NO_WINDOW 只隐藏控制台宿主（不闪 PowerShell 窗）；WinForms
    // 对话框是 GUI 窗口、由 STA 消息循环创建，不受其影响照常弹出。
    // spawn_blocking 里等，命令本身 async（不冻 UI）。
    let out = tauri::async_runtime::spawn_blocking(move || {
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-STA",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ])
            .creation_flags(0x0800_0000)
            .output()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("打开目录选择失败：{e}"))?;
    // trim BOM：子进程输出万一带头 BOM（脚本侧已用无 BOM encoder，双保险）。
    let path = String::from_utf8_lossy(&out.stdout)
        .trim_start_matches('\u{feff}')
        .trim()
        .to_string();
    Ok(if path.is_empty() { None } else { Some(path) })
}

/// 直查 GitHub latest（不经桥——桥挂了升级入口恰恰必须可用）。
/// 返回完整 rel（tag/notes/zip_url/published_at）：前端更新面板展示日志，
/// 确认后原样传回 update_self 由客户端自主完成下载与应用。
#[tauri::command]
async fn check_update_direct() -> Result<serde_json::Value, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let cur = current.clone();
    let checked = tauri::async_runtime::spawn_blocking(move || queqiao::update::check_latest(&cur))
        .await
        .map_err(|e| e.to_string())??;
    Ok(match checked {
        None => serde_json::json!({ "hasUpdate": false, "current": current }),
        Some(rel) => serde_json::json!({
            "hasUpdate": true, "current": current,
            "rel": serde_json::to_value(&rel).unwrap_or_default(),
        }),
    })
}

/// 客户端自主更新（桥挂了也必须能升级——2026-10-24 真机死结的根治）：
/// 下载（进度经 `update-progress` 事件推送，前端渲染进度条）→ 解包 staging
/// → 写客户端版 apply bat（重启目标=客户端）→ spawn 后返回，前端提示
/// "即将重启"再调 quit_app 交棒：bat 等客户端退出后换三件套并重启新版。
#[tauri::command]
async fn update_self(
    app: tauri::AppHandle,
    state: tauri::State<'_, BridgeState>,
    rel: serde_json::Value,
) -> Result<(), String> {
    use tauri::Emitter;
    let rel: queqiao::update::ReleaseInfo =
        serde_json::from_value(rel).map_err(|e| format!("更新信息无效：{e}"))?;
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let staging =
            queqiao::update::stage_update_with_progress(&rel, &home, "app", |recv, total| {
                let _ = app.emit(
                    "update-progress",
                    serde_json::json!({ "received": recv, "total": total }),
                );
            })?;
        let bat = queqiao::update::write_apply_bat(&staging, &home, true)?;
        std::process::Command::new(&bat)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW——bat 不闪控制台
            .spawn()
            .map_err(|e| format!("启动更新脚本失败：{e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 配合 update_self：前端渲染完"即将重启"后调用，退出交棒 apply bat。
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

/// 从 Node 版桥（qq-bridge）迁移数据：调安装目录随包的 migrate-from-node.ps1
/// （脚本非交互，参数直传；目标固定为本安装目录）。
#[tauri::command]
fn migrate_from_node(
    state: tauri::State<'_, BridgeState>,
    node_bridge: String,
    force: bool,
) -> Result<String, String> {
    let src = node_bridge.trim().to_string();
    if src.is_empty() {
        return Err("请填写 Node 版桥（qq-bridge）路径".to_owned());
    }
    if !std::path::Path::new(&src).join("config.json").exists() {
        return Err(format!(
            "{src} 下没有 config.json——请确认是 Node 版桥根目录"
        ));
    }
    let script = state.home.join("migrate-from-node.ps1");
    if !script.exists() {
        return Err(format!(
            "未找到迁移脚本 {}（完整安装应随包携带）",
            script.display()
        ));
    }
    let mut cmd = Command::new("powershell");
    cmd.arg("-NoProfile")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-File")
        .arg(&script)
        .arg("-NodeBridge")
        .arg(&src)
        .arg("-InstallDir")
        .arg(&state.home);
    if force {
        cmd.arg("-Force");
    }
    let out = cmd
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .map_err(|e| format!("启动迁移脚本失败：{e}"))?;
    // 脚本侧已把输出切 UTF-8（无 BOM）；万一仍带头 BOM，去之（双保险）。
    let stdout = String::from_utf8_lossy(&out.stdout)
        .trim_start_matches('\u{feff}')
        .trim()
        .to_string();
    let stderr = String::from_utf8_lossy(&out.stderr)
        .trim_start_matches('\u{feff}')
        .trim()
        .to_string();
    if !out.status.success() {
        return Err(format!("{stderr}\n{stdout}"));
    }
    Ok(stdout)
}

#[tauri::command]
fn bridge_start(app: tauri::AppHandle, state: tauri::State<'_, BridgeState>) -> Result<(), String> {
    state.spawn(&app)
}

#[tauri::command]
fn bridge_stop(state: tauri::State<'_, BridgeState>) -> Result<bool, String> {
    state.stop()
}

fn main() {
    // --version：三件套统一版本口径（升级自检对账用；GUI 壳也支持——
    // args 检查先于 Tauri 启动，打印即退不开窗口）。
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("queqiao-app {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    tauri::Builder::default()
        .manage(BridgeState {
            home: home_dir(),
            ..Default::default()
        })
        .invoke_handler(tauri::generate_handler![
            bridge_status,
            bridge_start,
            bridge_stop,
            bridge_log_tail,
            bridge_session_log,
            app_version,
            components_status,
            config_read_direct,
            roles_read_direct,
            console_token_read,
            start_dsh,
            open_snowluma_dir,
            migrate_from_node,
            check_update_direct,
            update_self,
            quit_app,
            pick_folder,
            start_snowluma
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            // 看门狗（客户端进程跑——桥卡死时告警仍可发）。
            {
                let state = app.state::<BridgeState>();
                start_watchdog(state.home.clone());
            }
            {
                let state = app.state::<BridgeState>();
                let found = find_bridge(&handle);
                *state.path.lock().unwrap() = found.clone();
                if let Some(p) = found {
                    println!("[app] 桥程序：{}", p.display());
                    // 自动启动桥；升级脚本重启时经一次性标记（state/bridge-autostart）
                    // 传递"升级前桥是否在跑"——桥被手动停了就不拉，保持用户意图。
                    // 读后即删；正常启动无标记，默认拉桥。
                    if take_bridge_autostart_flag(&state.home).unwrap_or(true) {
                        if let Err(e) = state.spawn(&handle) {
                            println!("[app] {e}");
                        }
                    } else {
                        println!("[app] 桥保持停止（升级前未运行）——需要时总览页一键启动");
                    }
                } else {
                    println!("[app] 未找到 queqiao.exe——UI 将显示引导");
                    let _ = handle.emit(
                        "bridge-state",
                        serde_json::json!({ "running": false, "missing": true }),
                    );
                }
            }

            // 系统托盘：显示窗口 / 启动桥 / 停止桥 / 退出（退出杀桥）。
            let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let start = MenuItem::with_id(app, "start", "启动桥", true, None::<&str>)?;
            let stop = MenuItem::with_id(app, "stop", "停止桥", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出（桥一并停止）", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &start, &stop, &quit])?;
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("图标"))
                .tooltip("鹊桥 QueQiao")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "start" => {
                        let state = app.state::<BridgeState>();
                        if let Err(e) = state.spawn(app) {
                            println!("[app] {e}");
                        }
                    }
                    "stop" => {
                        let state = app.state::<BridgeState>();
                        let _ = state.stop();
                        let _ = app.emit("bridge-state", serde_json::json!({ "running": false }));
                    }
                    "quit" => {
                        app.state::<BridgeState>().stop().ok();
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // 关窗 = 隐藏到托盘（桥继续跑）。
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("queqiao-app 运行失败");
}

/// 桥的 home（config.json/state 所在）：便携态 = exe 同目录；安装态 = 用户目录。
fn home_dir() -> std::path::PathBuf {
    if let Ok(home) = std::env::var("QUEQIAO_HOME") {
        return home.into();
    }
    // 安装态（resource 目录存在 binaries）用安装目录；否则 exe 同目录。
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        return dir.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| ".".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 看门狗健康判定：端口死/心跳活/忙（<5min）/忙超时/无在忙段的心跳停。
    #[test]
    fn watchdog_judge_health_busy_vs_dead() {
        assert!(!judge_health(None), "端口不通=死");
        assert!(judge_health(Some((true, None))), "心跳在=活");
        assert!(
            judge_health(Some((true, Some(999)))),
            "心跳在时在忙段仅展示"
        );
        assert!(
            judge_health(Some((false, Some(120)))),
            "心跳停但在忙 2min=忙不告警"
        );
        assert!(
            !judge_health(Some((false, Some(301)))),
            "忙超 5min=异常告警"
        );
        assert!(
            !judge_health(Some((false, None))),
            "心跳停且无在忙段=真卡死"
        );
    }

    #[test]
    fn bridge_autostart_flag_three_states() {
        let dir = std::env::temp_dir().join(format!("qq-flag-{}", std::process::id()));
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let marker = state.join("bridge-autostart");
        // 无标记：None（默认拉桥）
        assert_eq!(take_bridge_autostart_flag(&dir), None);
        // true：Some(true) 且读后即删（一次性语义）
        std::fs::write(&marker, "true").unwrap();
        assert_eq!(take_bridge_autostart_flag(&dir), Some(true));
        assert!(!marker.exists(), "标记须读后即删");
        // false：Some(false)——升级前桥被手动停，不拉
        std::fs::write(&marker, "false").unwrap();
        assert_eq!(take_bridge_autostart_flag(&dir), Some(false));
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 真机冒烟：三件套探测不 panic、结果可解释（具体值随环境，不断言）。
    #[test]
    fn probe_components_smoke() {
        let (dir, http) = snowluma_cfg(std::path::Path::new("."));
        println!("snowluma_cfg(本地 CWD) = ({dir}, {http})");
        let (dsh, snowluma, bridge) = probe_components(&dir);
        println!("probe = dsh:{dsh} snowluma:{snowluma} bridge:{bridge}");
        println!(
            "http_url_alive(3000) = {}",
            http_url_alive("http://127.0.0.1:3000")
        );
        println!(
            "find_dsh_exe = {:?}",
            find_dsh_exe().map(|p| p.display().to_string())
        );
        // homeDir 未配置：-like '**' 修复回归——必须判未运行。
        let (_, s2, _) = probe_components("");
        assert!(!s2, "homeDir 为空时 snowluma 必须判未运行");
    }

    /// httpUrl 缺位回落（2026-10-24 真机：config 从未有 httpUrl，OneBot 探测
    /// 恒假阴）——per-account 文件的 http 端点被拾取，坏 JSON 文件跳过。
    #[test]
    fn fallback_http_urls_reads_per_account_endpoints() {
        let dir = std::env::temp_dir().join(format!("qq-fb-{}", std::process::id()));
        let cfg = dir.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("onebot_123.json"),
            r#"{"networks":{"httpServers":[{"accessToken":"t","host":"127.0.0.1","port":3456}]}}"#,
        )
        .unwrap();
        std::fs::write(cfg.join("onebot_456.json"), "{ not json").unwrap();
        assert_eq!(
            fallback_http_urls(&dir.display().to_string()),
            vec!["http://127.0.0.1:3456".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// URL → 探测地址解析：IP 直用；localhost 走系统解析（原实现直接 parse
    /// SocketAddr 恒失败——主机名不是 IP 字面量）。
    #[test]
    fn probe_addrs_accepts_hostnames() {
        assert_eq!(
            probe_addrs("http://127.0.0.1:3000/"),
            vec!["127.0.0.1:3000".parse().unwrap()]
        );
        assert!(
            !probe_addrs("http://localhost:3000").is_empty(),
            "localhost 须能解析出探测地址"
        );
        assert!(probe_addrs("").is_empty());
    }
}

#[cfg(test)]
mod probe_fp_tests {
    /// 探测脚本必须排除 powershell 自身：探测命令行含 homeDir 明文，
    /// 双开客户端时 A 的探测命中 B 的探测 → SnowLuma 假阳"运行中"
    ///（2026-10-24 用户真机抓到：UI 显示运行中而实际未开）。
    #[test]
    fn probe_script_excludes_powershell_self() {
        let src = include_str!("main.rs");
        assert!(
            src.contains("$_.Name -ne 'powershell.exe' -and $_.CommandLine -like"),
            "snowluma 进程匹配必须排除 powershell（防探测自匹配假阳）"
        );
    }
}

#[cfg(test)]
mod direct_read_tests {
    use super::*;

    /// homeDir 空的显示层回落（三态）：进程命中即真；空配置时 HTTP 探活
    /// 代言（有人应答必有进程）；空配置且 HTTP 不通保持未运行（无法区分
    /// 没跑与没开 OneBot，指引一键启动是对的）。homeDir 有值时纯进程判定。
    #[test]
    fn snowluma_running_fallback_three_states() {
        assert!(
            snowluma_running("D:\\x\\SnowLuma", true, false),
            "进程在跑即真"
        );
        assert!(
            !snowluma_running("D:\\x\\SnowLuma", false, true),
            "有配置时 HTTP 不能代言进程"
        );
        assert!(
            snowluma_running("", false, true),
            "无配置 + HTTP 应答=有服务在跑"
        );
        assert!(
            !snowluma_running("", false, false),
            "无配置 + 无应答=未运行"
        );
        assert!(
            snowluma_running("  ", false, true),
            "空白配置 trim 后视同未配置——回落生效"
        );
    }

    fn tmp_home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("qq-app-direct-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("roles")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        dir
    }

    /// 桥离线直读：config.json（含 BOM 容错）与人格卡快照（净化白名单
    /// 同桥端）形状与 API 一致——设置页降级路径的数据契约。
    #[test]
    fn direct_reads_match_api_shape() {
        let home = tmp_home("shape");
        std::fs::write(home.join("config.json"), "\u{FEFF}{\"ownerQQ\": 10001}").unwrap();
        std::fs::write(home.join("roles").join("小鲸鱼.md"), "# 卡").unwrap();
        std::fs::write(home.join("roles").join("notes.txt"), "非卡").unwrap(); // 非 .md 忽略
        std::fs::write(
            home.join("state").join("current-role.json"),
            r#"{"role": "小鲸鱼", "perConv": {}}"#,
        )
        .unwrap();

        let cfg = read_config_json(&home).unwrap();
        assert_eq!(cfg["ownerQQ"], serde_json::json!(10001), "BOM 剥离后可解析");

        let v = read_roles_snapshot(&home).unwrap();
        assert_eq!(v["roles"], serde_json::json!(["小鲸鱼"]));
        assert_eq!(v["current"]["role"], serde_json::json!("小鲸鱼"));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 文件缺失/损坏：明确报错（UI 占位兜底），不 panic。
    #[test]
    fn direct_reads_fail_cleanly() {
        let home = tmp_home("fail");
        assert!(read_config_json(&home).is_err(), "config 缺失报错");
        // current-role 缺失不算错：current=null（与桥端一致）。
        std::fs::write(home.join("config.json"), "{}").unwrap();
        let v = read_roles_snapshot(&home).unwrap();
        assert_eq!(v["roles"], serde_json::json!([]));
        assert!(v["current"].is_null());
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[cfg(test)]
mod log_tail_tests {
    use super::*;

    /// 文件尾部口径与桥端 /api/logs/tail 一致：时间序老→新、跳过空行、n 封顶。
    #[test]
    fn tail_of_text_matches_bridge_api_order() {
        let text = "[07:57:15] a\n[07:57:47] b\n\n[07:58:22] c\n";
        assert_eq!(tail_of_text(text, 2), vec!["[07:57:47] b", "[07:58:22] c"]);
        assert_eq!(
            tail_of_text(text, 150),
            vec!["[07:57:15] a", "[07:57:47] b", "[07:58:22] c"]
        );
        assert!(tail_of_text("", 10).is_empty());
    }

    /// 崩溃时写了一半的多字节字符：有损解码，尾部照常读出；文件缺失明确报错
    ///（UI 回落到失败提示行）。
    #[test]
    fn tail_lines_survives_truncated_utf8() {
        let dir = std::env::temp_dir().join(format!("qq-app-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bridge.log");
        let mut bytes = "[07:58:22] [bridge] PANIC: 状态文件损坏"
            .as_bytes()
            .to_vec();
        bytes.truncate(bytes.len() - 2);
        std::fs::write(&path, &bytes).unwrap();

        let lines = tail_lines(&path, 10).unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("[07:58:22] [bridge] PANIC: "));
        assert!(
            tail_lines(&dir.join("nope.log"), 10).is_err(),
            "文件缺失报错"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 近期缓冲是环形的：超过上限丢最老的，顺序保持老→新。
    #[test]
    fn recent_line_buffer_is_bounded() {
        let mut buf = std::collections::VecDeque::new();
        for i in 0..(BRIDGE_LINE_BUFFER + 100) {
            push_recent_line(&mut buf, format!("line-{i}"));
        }
        assert_eq!(buf.len(), BRIDGE_LINE_BUFFER);
        assert_eq!(buf.front().map(String::as_str), Some("line-100"));
        assert_eq!(buf.back().map(String::as_str), Some("line-599"));
    }

    /// 探测输出三列按位对齐：homeDir 为空时 SnowLuma 列丢弃（`-like '**'` 恒
    /// 真），但桥那一列不能错位读到它——曾因 `&&` 短路跳过 it.next()，桥恒判「在」。
    #[test]
    fn parse_probe_output_keeps_columns_aligned() {
        assert_eq!(
            parse_probe_output("True|True|False", ""),
            (true, false, false)
        );
        assert_eq!(
            parse_probe_output("True|True|False", "D:\\x"),
            (true, true, false),
            "homeDir 有值时 SnowLuma 列照常采信"
        );
        assert_eq!(
            parse_probe_output("False|True|True", ""),
            (false, false, true)
        );
        assert_eq!(
            parse_probe_output("False|True|True", "D:\\x"),
            (false, true, true)
        );
        assert_eq!(parse_probe_output("", ""), (false, false, false));
    }
}

#[cfg(test)]
mod bridge_exit_tests {
    use super::*;

    /// 进程自己结束：拿到退出码（101 = Rust panic）并把它从槽位摘走。
    #[cfg(windows)]
    #[test]
    fn wait_bridge_exit_reports_self_exit_code() {
        let child = Command::new("cmd")
            .args(["/C", "exit", "101"])
            .creation_flags(0x0800_0000)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let slot = Mutex::new(Some(child));
        let pid = slot.lock().unwrap().as_ref().unwrap().id();
        let poll = std::time::Duration::from_millis(50);
        let status = wait_bridge_exit(&slot, pid, poll).unwrap();
        assert_eq!(status.code(), Some(101));
        assert!(slot.lock().unwrap().is_none(), "已结束的子进程从槽位摘走");
    }

    /// 槽里不是它（换成别的进程 / 已被 stop 摘走）：不是它的退出——不报、不动槽。
    #[cfg(windows)]
    #[test]
    fn wait_bridge_exit_ignores_other_process() {
        let child = Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .creation_flags(0x0800_0000)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let real_pid = child.id();
        let slot = Mutex::new(Some(child));
        let poll = std::time::Duration::from_millis(50);
        // Windows 的 pid 是 4 的倍数，u32::MAX 不可能是真实进程。
        assert!(wait_bridge_exit(&slot, u32::MAX, poll).is_none());
        assert!(slot.lock().unwrap().is_some(), "别人的进程不动槽");
        {
            let mut guard = slot.lock().unwrap();
            let child = guard.as_mut().unwrap();
            let _ = child.kill();
            let _ = child.wait();
            *guard = None;
        }
        assert!(wait_bridge_exit(&slot, real_pid, poll).is_none());
    }
}

#[cfg(test)]
mod event_capability_tests {
    /// UI 用到 T.event.listen 就必须有 capability 授权：Tauri 2 对插件命令
    /// （plugin:event|listen）查授权表，没有 capability 就一律拒绝。应用自定义
    /// 命令不走 ACL——于是按钮、卡片全正常，唯独事件流静默失效（实时日志 /
    /// 桥状态 / 更新进度自 2026-10-22 建工程起从未生效，2026-12-12 才发现）。
    #[test]
    fn capability_grants_event_listen_to_main_window() {
        let cap: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        let perms = cap["permissions"]
            .as_array()
            .expect("capabilities/default.json 须有 permissions 数组");
        assert!(
            perms.contains(&serde_json::json!("core:event:allow-listen")),
            "缺 core:event:allow-listen：{perms:?}"
        );
        assert_eq!(
            cap["windows"],
            serde_json::json!(["main"]),
            "授权对象须是主窗口 main"
        );
    }

    /// 界面注册的事件监听清单：增删任何一路都该是有意的，连同这里的断言。
    #[test]
    fn ui_registers_expected_event_listeners() {
        let ui = include_str!("../ui/index.html");
        for ev in [
            "bridge-log",
            "bridge-state",
            "bridge-exit",
            "update-progress",
        ] {
            assert!(
                ui.contains(&format!("T.event.listen('{ev}'")),
                "UI 应监听 {ev}"
            );
        }
    }
}
