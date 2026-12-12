//! 鹊桥（QueQiao）—— QQ ↔ DeepSeek Harness 桥接主程序。
//!
//! 当前形态（M4 编排批次）：OneBot 事件流 → core 决策（Orchestrator）→ 动作
//! 执行。SendPrompt 的 DSH 投递全链（会话管理/prompt 构造）与控制台、看门狗
//! 在后续批次接入——当前动作以结构化日志输出（决策闭环已可观测）。
//!
//! Node 版（qq-bridge）是权威参照实现：行为契约以其 43 个 audit 脚本为准。

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use queqiao_core::action::{BridgeAction, BridgeEvent};
use queqiao_core::diary::CivilTime;
use queqiao_core::runtime::DecideRules;
use queqiao_core::triggers::TriggerRules;
use queqiao_dsh::client::{AuthSources, DshClient, ReqwestTransport};
use queqiao_dsh::port::{discover_dsh_base_url, encoded_port_scan_command};
use queqiao_onebot::client::OneBotHttpClient;
use queqiao_onebot::conn::{
    AccountEndpoints, LoginProbe, discover_connection, parse_account_config,
};
use queqiao_onebot::event::{
    MessageBody, OneBotEvent, VoiceRef, extract_text_with_voice_placeholder, extract_voices,
};
use queqiao_onebot::ws::EventStream;

use queqiao::config::ConfigFile;
use queqiao::orchestrator::Orchestrator;
use queqiao::update;

/// 消息是否 @ 了 bot（at 段 qq 匹配——self_id 本批从 login_info 取，简化为
/// 任意 at 段都视为 @ 自己之外的目标：at_me 需要精确 self_id，接线批次补全）。
fn now_local_str(_now_ms: u64) -> String {
    // kernel32 GetLocalTime（非 Windows 回落毫秒数）。
    queqiao::logging::local_timestamp().unwrap_or_else(|| _now_ms.to_string())
}

fn at_self(body: &MessageBody) -> bool {
    match body {
        MessageBody::Array(segments) => segments.iter().any(|s| {
            s.get("type").and_then(|t| t.as_str()) == Some("at")
                && s.get("data").and_then(|d| d.get("qq")).is_some()
        }),
        MessageBody::Text(_) => false,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

// ── 启动补拉（离线消息回填）：IO 编排层 ─────────────────────────────────────
//
// 判定纯函数在 queqiao::backfill（可离线单测）；本函数只做网络调用 + 入库
// + 推进决策循环。reqwest blocking 约束 → spawn_blocking 里跑。

/// 补拉单群：拉历史 → 选出缺口 → 入库 → 推 MessageArrived。
/// 返回 (选中数, 触发词命中的条数)。
fn backfill_group(
    social: &std::sync::Arc<std::sync::Mutex<queqiao::social_store::SocialStore>>,
    onebot: &OneBotHttpClient,
    group: u64,
    self_uin: u64,
    tx: &tokio::sync::mpsc::Sender<BridgeEvent>,
) -> (usize, usize) {
    let key = format!("group:{group}");
    let now = now_ms();
    // 水位与已见集合在锁内取快照（唤醒词判定也要持久 wakeConfig——
    // 补拉复刻主流程：入库走 append_message，事件推进决策循环）。
    let (watermark_ms, seen_ids) = {
        let Ok(s) = social.lock() else {
            return (0, 0);
        };
        let Some(st) = s.conversation(&key) else {
            return (0, 0); // 未注册会话（无历史消息）——不凭空建
        };
        let seen: HashSet<String> = st
            .recent_messages
            .iter()
            .chain(st.unread.iter())
            .map(|m| m.message_id.clone())
            .filter(|m| !m.is_empty())
            .collect();
        (st.last_incoming_at, seen)
    };
    let Ok(raw) = onebot.call(
        "get_group_msg_history",
        serde_json::json!({ "group_id": group, "count": queqiao::backfill::BACKFILL_COUNT }),
    ) else {
        queqiao::logging::log(&format!(
            "[backfill] {key} 历史拉取失败——跳过（正常消息流不受影响）"
        ));
        return (0, 0);
    };
    let candidates = queqiao::backfill::parse_history(&raw);
    // message_seq 去重桥侧没有水位可对（append_message 不记该字段）——
    // message_id 集合 + 时间窗判定为主；seq 维度留给 select 内部（None 恒过）。
    let selected = queqiao::backfill::select_backfill(
        group,
        &candidates,
        &seen_ids,
        None,
        watermark_ms,
        now,
        self_uin,
    );
    if selected.is_empty() {
        return (0, 0);
    }
    let n = selected.len();
    queqiao::logging::activity(&format!("[backfill] {key} 补拉回填 {n} 条停机窗口消息"));
    let mut triggered = 0usize;
    for c in &selected {
        let incoming = queqiao_core::action::IncomingMessage {
            key: key.clone(),
            seq: 0, // append_message 分配持久 seq（与主流程一致）
            message_id: c.message_id.to_string(),
            sender: c.sender.clone(),
            user_id: c.user_id.clone(),
            text: c.text.clone(),
            is_self: c.sent_by_self,
            at_me: c.at_me,
            reply_to_me: false,
            time_ms: c.time_ms,
        };
        {
            let Ok(mut s) = social.lock() else { break };
            s.append_message(&key, &incoming, now);
            s.save();
        }
        // 推进决策循环：触发词照常判定（bootstrap/keyword/atMention…），
        // 不硬造唤醒——全部不命中时由 proactiveCheck 兜底补看未读。
        let _ = tx.try_send(BridgeEvent::MessageArrived(Box::new(incoming)));
        triggered += 1;
    }
    (n, triggered)
}

/// 启动补拉总入口（spawn_blocking 里跑）：逐群串行，失败不拦后续。
///
/// **同步竞态防御（2026-11-15 真机实锤）**：WS 首连成功 ≠ SnowLuma 历史库
/// 就绪——它登录后还有一步漫游同步（OneBot.HistorySync，真机耗时 19s：
/// 桥 08:16:46 首拉时停机窗口的 15 条消息还没进它的库，08:17:05 才
/// fetched=15 stored=15；补拉已结束，AI 早上只接了昨晚 21:40 前的话）。
/// 首拉 0 条且「存在停机间隔」（水位距启动 >10min——真有停机才可能漏）
/// 时按 10s/20s/40s/60s 退避重试，任一轮有增量后再拉一轮确认无新增
/// 即停；正常在线重启（水位就在眼前）零重试不拖启动。
fn run_startup_backfill(
    social: std::sync::Arc<std::sync::Mutex<queqiao::social_store::SocialStore>>,
    onebot: OneBotHttpClient,
    groups: Vec<u64>,
    self_uin: u64,
    tx: &tokio::sync::mpsc::Sender<BridgeEvent>,
) {
    const RETRY_DELAYS_MS: [u64; 4] = [10_000, 20_000, 40_000, 60_000];
    const DOWNTIME_MIN_MS: u64 = 10 * 60_000;
    if groups.is_empty() {
        return;
    }
    let boot = now_ms();
    queqiao::logging::log(&format!(
        "[backfill] 启动补拉开始：{} 个白名单群（停机窗口消息对账）",
        groups.len()
    ));
    let mut total = 0usize;
    let mut triggered = 0usize;
    for g in groups {
        let (n, t) = backfill_group(&social, &onebot, g, self_uin, tx);
        total += n;
        triggered += t;
        // 首拉 0 条 + 真停机过 → 可能撞上 SnowLuma 登录同步未完成，退避重试。
        if n == 0 {
            let watermark = social
                .lock()
                .ok()
                .and_then(|s| {
                    s.conversation(&format!("group:{g}"))
                        .map(|st| st.last_incoming_at)
                })
                .unwrap_or(0);
            if watermark == 0 || boot.saturating_sub(watermark) <= DOWNTIME_MIN_MS {
                continue; // 在线重启或新会话——无停机间隔，不重试
            }
            queqiao::logging::log(&format!(
                "[backfill] group:{g} 首拉 0 条且存在停机间隔（水位 {}s 前）——等待 SnowLuma 登录同步后重试",
                boot.saturating_sub(watermark) / 1000
            ));
            let mut round = 0;
            while round < RETRY_DELAYS_MS.len() {
                std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAYS_MS[round]));
                let (n2, t2) = backfill_group(&social, &onebot, g, self_uin, tx);
                total += n2;
                triggered += t2;
                if n2 > 0 {
                    // 有增量：再拉一轮确认收尾（同步可能分批到）。
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    let (n3, t3) = backfill_group(&social, &onebot, g, self_uin, tx);
                    total += n3;
                    triggered += t3;
                    break;
                }
                round += 1;
            }
        }
    }
    queqiao::logging::log(&format!(
        "[backfill] 启动补拉完成：回填 {total} 条，其中 {triggered} 条已推进决策循环"
    ));
}

/// 本地民用时间（时区换算——本机当前时区取系统本地时间的小时/分钟）。
fn now_local() -> CivilTime {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // 简化：用 UTC+8（部署环境为中国时区）。完整时区库（chrono-tz）在控制台
    // 批次按需引入。
    let secs_per_day = 86_400;
    let days = now / secs_per_day;
    let secs_today = (now % secs_per_day + 8 * 3600) % secs_per_day;
    let hour = (secs_today / 3600) as u8;
    let minute = ((secs_today % 3600) / 60) as u8;
    // 自 1970-01-01 起的天数转 civil（无时区库的平年近似——2026 年窗口内准确）。
    let mut year = 1970i32;
    let mut remaining = days;
    loop {
        let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
        let len = if leap { 366 } else { 365 };
        if remaining >= len {
            remaining -= len;
            year += 1;
        } else {
            break;
        }
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let month_lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 1u8;
    let mut day = remaining as u32;
    for len in month_lengths {
        if day < len {
            break;
        }
        day -= len;
        month += 1;
    }
    CivilTime {
        date: queqiao_core::diary::CivilDate {
            year,
            month,
            day: day as u8 + 1,
        },
        hour,
        minute,
    }
}

/// 读 SnowLuma per-account 配置（token 自发现的数据源）。
fn read_accounts(home: &std::path::Path) -> Vec<AccountEndpoints> {
    let mut accounts = Vec::new();
    let Ok(entries) = std::fs::read_dir(home.join("config")) else {
        return accounts;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(uin) = queqiao_onebot::conn::account_file_uin(&name) else {
            continue;
        };
        if let Ok(text) = std::fs::read_to_string(entry.path())
            && let Some(account) = parse_account_config(uin, &text)
        {
            accounts.push(account);
        }
    }
    accounts.sort_by(|a, b| a.uin.cmp(&b.uin));
    accounts
}

struct HttpProbe;

impl LoginProbe for HttpProbe {
    fn probe(&mut self, base_url: &str, token: &str) -> Option<serde_json::Value> {
        OneBotHttpClient::new(base_url, token, 5000)
            .get_login_info()
            .ok()
    }
}

/// PowerShell 扫描 DSH 端口（复用 M2 的脚本常量）。
fn scan_dsh_ports() -> Vec<u16> {
    let Ok(out) = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-EncodedCommand",
            &encoded_port_scan_command(),
        ])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|t| t.parse::<u16>().ok())
        .filter(|p| *p > 0)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect()
}

/// 运行中重探测 DSH 基址：DSH 重启端口常态漂移（3080→6411→11831→10690，
/// 2026-10 真机连漂三次），mux 重连失败时调用——同启动期链（config 基址 →
/// 扫进程端口逐个 verify）。阻塞（powershell 扫描秒级），须 spawn_blocking。
fn rediscover_dsh_base(cfg_base: &str) -> Option<String> {
    let yaml = std::env::var("USERPROFILE")
        .ok()
        .map(|h| {
            std::path::PathBuf::from(h)
                .join(".dsh")
                .join(".credentials.yaml")
        })
        .and_then(|p| std::fs::read_to_string(p).ok())?;
    let secret = queqiao_dsh::auth::parse_browser_session_secret(&yaml)?;
    let dsh_ok = |base: &str| {
        let sources = AuthSources {
            launch_token: String::new(),
            token_explicit: false,
            secret: Box::new(move || Some(secret)),
            rediscover_token: None,
        };
        let mut client = DshClient::new(base, ReqwestTransport::new(5000), sources, false);
        client
            .call_unary("settings/describe", None, now_ms())
            .is_ok()
    };
    let ports = scan_dsh_ports();
    discover_dsh_base_url(&ports, cfg_base, dsh_ok)
}

/// mux 重连失败路径共用：探测 DSH 新基址，漂移则切换共享 client
/// （后续 HTTP 投递/mux 连接自动跟随；未漂移或探测不到则不动）。
async fn switch_if_drifted(
    dsh: &std::sync::Arc<std::sync::Mutex<DshClient<ReqwestTransport>>>,
    cfg_base: &str,
) {
    let cfg_base = cfg_base.to_owned();
    let found = tokio::task::spawn_blocking(move || rediscover_dsh_base(&cfg_base))
        .await
        .ok()
        .flatten();
    if let Some(nb) = found
        && let Ok(mut c) = dsh.lock()
        && c.base_url() != nb
    {
        queqiao::logging::log(&format!("DSH 已漂移：{} -> {nb}", c.base_url()));
        c.set_base_url(&nb);
    }
}

fn main() {
    // --version：三件套统一版本口径（升级自检对账用——`queqiao-*.exe
    // --version` 输出 "<名称> <版本>"，见 upgrade_reconcile 版本对账）。
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("{} {}", queqiao_core::APP_NAME, env!("CARGO_PKG_VERSION"));
        return;
    }
    // 本地 embedding 的 env 落定（fastembed 缓存目录 / HF 镜像）——必须在
    // 任何线程/runtime 创建前单线程调用。
    queqiao::embedding::init_env();
    // 单实例（第一道，向导之前——向导也绑同一端口）：已有健康鹊桥 → 秒退
    //（2026-11-01 真机三桥事故根治——多实例重复收发消息、回合互踩）。
    // 此处用 env/默认口；配置口在主流程合流处再探一道。
    let probe_port = std::env::var("QUEQIAO_CONSOLE_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3100);
    if queqiao::tools_api::probe_existing_instance(probe_port) {
        println!("已有鹊桥实例运行于 127.0.0.1:{probe_port}，本进程退出（多实例会重复收发消息）");
        return;
    }
    let cfg_path = queqiao::paths::config_path();
    let first_run = !cfg_path.exists();
    let cfg = if first_run {
        // 首次运行：起设置向导（控制台 + 自动开浏览器），保存后继续启动。
        let console_state = std::sync::Arc::new(queqiao::console::ConsoleState {
            config_path: cfg_path.clone(),
            current: std::sync::Mutex::new(queqiao::config::Config::default()),
            first_run: std::sync::atomic::AtomicBool::new(true),
        });
        let port = std::env::var("QUEQIAO_CONSOLE_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(3100);
        {
            let cs = console_state.clone();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().expect("setup runtime");
                rt.block_on(async move {
                    // 向导模式：仅控制台路由（ToolApiState 依赖的连接发现还没跑）。
                    let app = axum::Router::new()
                        .merge(queqiao::console::router(cs))
                        .fallback(queqiao::console::router_fallback);
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                        .await
                        .expect("绑定控制台端口失败（3100 被占用？设 QUEQIAO_CONSOLE_PORT 换口）");
                    println!("首次使用：请在浏览器完成初始设置 → http://127.0.0.1:{port}");
                    queqiao::console::open_browser(&format!("http://127.0.0.1:{port}"));
                    let _ = axum::serve(listener, app).await;
                });
            });
        }
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if !console_state
                .first_run
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        ConfigFile::load(&cfg_path).expect("首次保存后的 config 加载失败")
    } else {
        match ConfigFile::load(&cfg_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("配置加载失败：{e}（{}）", cfg_path.display());
                eprintln!("修正后重试，或删除该文件重新进入首次设置向导。");
                std::process::exit(1);
            }
        }
    };
    let mut cfg = cfg.config().clone();
    // 单实例：控制台端口已有健康鹊桥 → 本进程直接退出（2026-11-01 真机
    // 三桥事故根治——多实例会重复收发消息、回合互踩；第二实例在此秒退，
    // 无论它由客户端重拉还是手动误启）。
    if queqiao::tools_api::probe_existing_instance(cfg.console_port) {
        println!(
            "已有鹊桥实例运行于 127.0.0.1:{}，本进程退出（多实例会重复收发消息）",
            cfg.console_port
        );
        return;
    }
    queqiao::logging::init(&queqiao::paths::queqiao_home());
    queqiao::logging::install_panic_hook();
    // 默认安全（向导完成/正常启动两分支的共同后置）：consoleToken 缺位即
    // 生成并写回——控制台 API 鉴权不再依赖用户手填。
    cfg.ensure_console_token(&cfg_path);
    println!(
        "{} {} — 鹊桥主程序（M4 编排：OneBot 事件 → core 决策 → 动作日志）",
        queqiao_core::APP_NAME,
        env!("CARGO_PKG_VERSION")
    );

    // 发现段全部同步（reqwest blocking 不嵌 tokio——M2/M3 同款约束）。
    // SnowLuma 缺位等待重试（30s 一轮，无限——升级重启/开机自启常早于它；
    // 期间日志可见，就绪后自动进入决策循环）。
    let setup = loop {
        match discover(cfg.clone()) {
            Some(s) => break s,
            None => {
                queqiao::logging::log(
                    "SnowLuma 未就绪（未运行或 OneBot 未开启），30 秒后重试——就绪后自动继续",
                );
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        }
    };
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(run(setup));
}

/// 启动期同步发现：OneBot 连接 + DSH 基址（含端口自适应）。
struct Setup {
    ws_url: String,
    ws_token: String,
    /// bot 自身 QQ 号（补拉的回显判定用——历史接口的 user_id 与之匹配即跳过）。
    self_uin: u64,
    /// 同步 discover 阶段构建（reqwest blocking client 不得在 async
    /// 上下文创建——runtime-in-runtime panic）。
    onebot_http: OneBotHttpClient,
    cfg: queqiao::config::Config,
    dsh: std::sync::Arc<std::sync::Mutex<DshClient<ReqwestTransport>>>,
    sessions: std::sync::Arc<std::sync::Mutex<queqiao::session_manager::SessionManager>>,
    social: std::sync::Arc<std::sync::Mutex<queqiao::social_store::SocialStore>>,
    /// 黑话学习会话管理器（独立映射文件/工作区/preset；加载失败为 None——
    /// 仅停用自动提取，不拦桥启动）。
    slang_learner:
        Option<std::sync::Arc<std::sync::Mutex<queqiao::session_manager::SessionManager>>>,
}

fn discover(cfg: queqiao::config::Config) -> Option<Setup> {
    let home = std::path::PathBuf::from(&cfg.snowluma.home_dir);
    let accounts = read_accounts(&home);
    println!("SnowLuma 账号配置：{} 份", accounts.len());
    let mut probe = HttpProbe;
    let Ok(found) = discover_connection(
        &mut probe,
        Some(&cfg.snowluma.access_token),
        &cfg.snowluma.http_url,
        &accounts,
    ) else {
        // SnowLuma 未就绪不是致命错（升级重启/开机自启常早于它）：调用方
        // 带间隔重试，就绪后自动进入决策循环——检查更新等控制台能力不受影响。
        return None;
    };
    println!(
        "OneBot 已发现：账号 {}（{}）via {}",
        found
            .self_info
            .get("user_id")
            .and_then(|v| v.as_u64())
            .unwrap_or_default(),
        found
            .self_info
            .get("nickname")
            .and_then(|v| v.as_str())
            .unwrap_or("?"),
        found.source
    );

    // DSH 客户端（铸 Cookie + 端口自适应）与 DSH 会话管理器。
    let secret = std::env::var("USERPROFILE")
        .ok()
        .map(|p| std::path::PathBuf::from(p).join(".dsh"))
        .and_then(|home| std::fs::read_to_string(home.join(".credentials.yaml")).ok())
        .and_then(|text| queqiao_dsh::auth::parse_browser_session_secret(&text));
    let dsh_ok = |base: &str| {
        let Some(secret) = secret else { return false };
        let sources = AuthSources {
            launch_token: String::new(),
            token_explicit: false,
            secret: Box::new(move || Some(secret)),
            rediscover_token: None,
        };
        let mut client = DshClient::new(base, ReqwestTransport::new(5000), sources, false);
        client
            .call_unary("settings/describe", None, now_ms())
            .is_ok()
    };
    let dsh_base = if dsh_ok(&cfg.dsh.base_url) {
        cfg.dsh.base_url.clone()
    } else {
        let ports = scan_dsh_ports();
        discover_dsh_base_url(&ports, &cfg.dsh.base_url, dsh_ok)
            .unwrap_or_else(|| cfg.dsh.base_url.clone())
    };
    println!("DSH 基址：{dsh_base}");

    let secret_for_client = secret;
    let sources = AuthSources {
        launch_token: cfg.dsh.auth_token.clone(),
        token_explicit: !cfg.dsh.auth_token.is_empty(),
        secret: Box::new(move || secret_for_client),
        rediscover_token: None,
    };
    let dsh = std::sync::Arc::new(std::sync::Mutex::new(DshClient::new(
        &dsh_base,
        ReqwestTransport::new(30_000),
        sources,
        cfg.dsh.allow_remote,
    )));
    let agent_dir = if cfg.session_cwd.is_empty() {
        "state/agents".to_owned()
    } else {
        cfg.session_cwd.clone()
    };
    let preset = cfg.social_v2.agent_preset.clone();
    // 两个状态文件的 expect 只剩 I/O 读失败才会触发：内容损坏已在加载层隔离
    // 并按空态启动（2026-12-11 真机：social-v2.json 被蓝屏清零，这里曾是硬
    // panic，桥连崩四次起不来）。成因不明的读失败不带着来路不明的状态起桥。
    let sessions = std::sync::Arc::new(std::sync::Mutex::new(
        queqiao::session_manager::SessionManager::new(
            dsh.clone(),
            &queqiao::paths::sessions_path(),
            &preset,
            &cfg.workspace_title,
            &agent_dir,
        )
        .expect("sessions.json 读取失败"),
    ));
    {
        let d = &cfg.dsh;
        if let Ok(mut m) = sessions.lock() {
            m.set_dsh_model(&d.provider, &d.model, &d.reasoning_effort);
        }
    }
    // 升级自检（v0.5.1 起）：版本变化 → 部署随包 preset 到 ~/.dsh + 请求
    // 旧 MCP 退出（DSH 对 stdio MCP 子进程有 respawn，无需重启 DSH）；
    // 并退役全部 QQ 会话——DSH 会话创建时快照工具列表与 preset，重建后
    // 的新会话才用新版（顺带自愈会话快照残留）；桥侧记忆全保留。
    {
        let install_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let reconcile = queqiao::upgrade_reconcile::run(&install_dir);
        for n in &reconcile.notes {
            queqiao::logging::activity(n);
        }
        // 复活了未应用的就绪更新：apply bat 已在跑（先 kill 本进程再换装
        // 重启新版）——立即退出，别再起 DSH 连接/工具面/主循环（起来也会
        // 被 bat 杀掉，白忙一场还可能留下半初始化状态）。discover 返回
        // None 会让 main 重试循环再睡 30s——不能走那条路，直接进程退出。
        if reconcile.exit_for_apply {
            queqiao::logging::log("检测到未应用的就绪更新——apply 脚本已接管，本进程退出");
            std::process::exit(0);
        }
        if reconcile.retire_needed
            && let Ok(mut m) = sessions.lock()
        {
            let keys: Vec<String> = m.mappings().keys().cloned().collect();
            for k in &keys {
                m.retire(k);
            }
            queqiao::logging::activity(&format!(
                "升级自检：退役 {} 个 DSH 会话（下次消息触发重建，新工具与新 preset 生效）",
                keys.len()
            ));
        }
    }
    // 黑话学习会话（Node ensureSlangLearnerSession 同构）：独立映射文件 +
    // 独立 agent 目录 + learner preset（preset fail-closed 由管理器承担）。
    let home = queqiao::paths::queqiao_home();
    let slang_learner = match queqiao::session_manager::SessionManager::new(
        dsh.clone(),
        &home.join("state").join("slang-session.json"),
        &cfg.slang.learner_preset,
        &cfg.slang.workspace_title,
        &home.join("state").join("slang-agent").display().to_string(),
    ) {
        Ok(m) => Some(std::sync::Arc::new(std::sync::Mutex::new(m))),
        Err(e) => {
            queqiao::logging::log(&format!(
                "[slang] 学习会话管理器初始化失败，自动提取停用：{e}"
            ));
            None
        }
    };

    let social = std::sync::Arc::new(std::sync::Mutex::new(
        queqiao::social_store::SocialStore::load(
            &queqiao::paths::social_v2_path(),
            cfg.owner_qq.map(|o| o.0),
        )
        .expect("social-v2.json 读取失败"),
    ));

    // 账号开了 OneBot HTTP 但没开 WS（或配置缺 wsServers）：与 SnowLuma 未就绪
    // 同路等待重试——用户在 SnowLuma 里补开 WS 后自动继续，不 panic。
    let ws = found.ws.as_ref()?;
    let self_uin = found
        .self_info
        .get("user_id")
        .and_then(|v| v.as_u64())
        .unwrap_or_default();
    Some(Setup {
        ws_url: format!("ws://{}:{}", ws.host, ws.port),
        ws_token: ws.token.clone(),
        self_uin,
        onebot_http: OneBotHttpClient::new(&found.base_url, &found.token, 8000),
        cfg,
        dsh,
        sessions,
        social,
        slang_learner,
    })
}

// ── 黑话自动提取管线（Node bridge.js slang 段的编排面）──────────────────────

/// 在途学习回合的观察者：mux 事件喂 collector，turn 终结时把全文交回提取任务。
struct SlangWatch {
    session_id: String,
    collector: queqiao_dsh::turn::TurnCollector,
    done: Option<tokio::sync::oneshot::Sender<queqiao_dsh::turn::TurnEnd>>,
}

#[derive(Default)]
struct SlangPipeline {
    /// 每会话滚动窗口（内存态——Node 同款，重启即清）。
    windows: std::collections::HashMap<String, Vec<queqiao_core::slang::SlangWindowItem>>,
    /// 每会话上次提取时间（触发冷却）。
    cooldowns: std::collections::HashMap<String, u64>,
    watch: Option<SlangWatch>,
}

/// 喂窗口 + 触发判定 + 派发提取任务（Node feedSlangWindow /
/// maybeQueueSlangExtraction；冷却在派发时即置——Node 同款，失败也不连环重试）。
async fn maybe_slang_extract(
    pipe: &std::sync::Arc<std::sync::Mutex<SlangPipeline>>,
    learner: &Option<std::sync::Arc<std::sync::Mutex<queqiao::session_manager::SessionManager>>>,
    slang_cfg: &queqiao::config::SlangConfig,
    msg: &queqiao_core::action::IncomingMessage,
    now: u64,
    reconnect: &std::sync::Arc<tokio::sync::Notify>,
    slang_busy: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let auto_research = slang_cfg.auto_research;
    let thresholds = slang_cfg.inference_thresholds.clone();
    let Some(learner) = learner else { return };
    // 串行闸（Node slangTaskChain）：swap 既测又置，竞态安全；不通过即放弃
    // （本条消息只算喂窗，下一条再触发）。
    if slang_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let (prompt, window_len) = {
        let Ok(mut guard) = pipe.lock() else {
            slang_busy.store(false, std::sync::atomic::Ordering::SeqCst);
            return;
        };
        // guard 的 Deref 会打散字段级借用精度（windows 与 cooldowns 冲突），
        // 先解引用成 &mut SlangPipeline。
        let p: &mut SlangPipeline = &mut guard;
        let last = p.cooldowns.get(&msg.key).copied().unwrap_or(0);
        let window = p.windows.entry(msg.key.clone()).or_default();
        if !queqiao_core::slang::feed_window(
            window,
            &msg.sender,
            &msg.text,
            msg.time_ms,
            msg.is_self,
        ) {
            return;
        }
        let len = window.len();
        if !queqiao_core::slang::should_extract(
            slang_cfg.enabled,
            len,
            slang_cfg.extract_min_messages,
            now.saturating_sub(last),
            slang_cfg.extract_cooldown_ms,
        ) {
            slang_busy.store(false, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        let prompt = queqiao_core::slang::build_extraction_prompt(window);
        p.cooldowns.insert(msg.key.clone(), now);
        (prompt, len)
    };
    queqiao::logging::log(&format!(
        "[slang] {} 攒够 {window_len} 条（≥{}），派发提取任务",
        msg.key, slang_cfg.extract_min_messages
    ));
    let pipe = pipe.clone();
    let slang_busy = slang_busy.clone();
    let learner = learner.clone();
    let key = msg.key.clone();
    let reconnect = reconnect.clone();
    tokio::spawn(async move {
        run_slang_extraction(
            &pipe,
            &learner,
            &key,
            prompt,
            window_len,
            &reconnect,
            auto_research,
            thresholds,
            &slang_busy,
        )
        .await;
    });
}

/// 一次提取任务（Node runSlangExtraction）：确保学习会话 → 注册回合观察 →
/// 投递 → 等回合全文 → 解析候选入库 → 已消费消息滑出窗口。任何失败保留
/// 窗口（冷却已置，稍后再试）；结束统一释放 busy 与 watch。
#[allow(clippy::too_many_arguments)]
async fn run_slang_extraction(
    pipe: &std::sync::Arc<std::sync::Mutex<SlangPipeline>>,
    learner: &std::sync::Arc<std::sync::Mutex<queqiao::session_manager::SessionManager>>,
    key: &str,
    prompt: String,
    consumed: usize,
    reconnect: &std::sync::Arc<tokio::sync::Notify>,
    auto_research: bool,
    thresholds: Vec<u32>,
    slang_busy: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    const LEARNER_KEY: &str = "slang-learner";
    // ① 学习会话（preset fail-closed / 404 重建由管理器承担）。
    let ensure = {
        let learner = learner.clone();
        tokio::task::spawn_blocking(move || {
            let mut m = learner.lock().map_err(|e| e.to_string())?;
            m.ensure_session(LEARNER_KEY)
        })
        .await
        .unwrap_or_else(|e| Err(format!("join：{e}")))
    };
    let session_id = match ensure {
        Ok(sid) => sid,
        Err(e) => {
            queqiao::logging::log(&format!("[slang] 学习会话不可用，本次提取跳过：{e}"));
            release_slang_pipe(pipe, slang_busy);
            return;
        }
    };
    // ② 注册回合观察（必须先于投递——turn/start 丢了文本收不齐）。
    let (tx, rx) = tokio::sync::oneshot::channel();
    if let Ok(mut p) = pipe.lock() {
        p.watch = Some(SlangWatch {
            session_id: session_id.clone(),
            collector: queqiao_dsh::turn::TurnCollector::new(),
            done: Some(tx),
        });
    }
    // ②′ mux 重连重放 follow（学习会话可能是新映射或 404 重建后的新 id）；
    // 等 1.5s 让跟随建立后再投递——否则 prompt 触发的回合事件先于 follow 丢失。
    reconnect.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    // ③ 投递提取 prompt。
    let delivered = {
        let learner = learner.clone();
        let prompt = prompt.clone();
        tokio::task::spawn_blocking(move || {
            let mut m = learner.lock().map_err(|e| e.to_string())?;
            m.deliver_prompt(LEARNER_KEY, &prompt)
        })
        .await
        .unwrap_or_else(|e| Err(format!("join：{e}")))
    };
    if let Err(e) = delivered {
        queqiao::logging::log(&format!("[slang] 提取 prompt 投递失败（{key}）：{e}"));
        release_slang_pipe(pipe, slang_busy);
        return;
    }
    // ④ 等回合全文（120s 超时——学习会话不提问不审批，失败形态即超时/空回合）。
    match tokio::time::timeout(std::time::Duration::from_secs(120), rx).await {
        Ok(Ok(turn)) if !turn.text.trim().is_empty() => {
            let cands = queqiao_core::slang::parse_extraction_json(&turn.text);
            // ⑤ 入库：证据取共享窗口前 consumed 条（本次语料——提取期间可能
            // 又喂了新消息，不参与本次证据）。
            let evidence_window: Vec<_> = {
                match pipe.lock() {
                    Ok(p) => p
                        .windows
                        .get(key)
                        .map(|w| w.iter().take(consumed).cloned().collect())
                        .unwrap_or_default(),
                    Err(_) => Vec::new(),
                }
            };
            let home = queqiao::paths::queqiao_home();
            let key_owned = key.to_owned();
            let stored = tokio::task::spawn_blocking(move || {
                let file = queqiao::slang_store::slang_file(&home);
                let mut entries = queqiao::slang_store::load(&file)?;
                let now_iso = queqiao::logging::local_timestamp().unwrap_or_default();
                let (added, updated) = queqiao_core::slang::upsert_candidates(
                    &mut entries,
                    &key_owned,
                    &evidence_window,
                    &cands,
                    &now_iso,
                );
                queqiao::slang_store::save(&file, entries)?;
                Ok::<(usize, usize), String>((added, updated))
            })
            .await
            .unwrap_or_else(|e| Err(format!("join：{e}")));
            match stored {
                Ok((added, updated)) => {
                    queqiao::logging::log(&format!(
                        "[slang] 提取完成（{key}）：新增 {added} 条候选，更新 {updated} 条"
                    ));
                    // ⑥ 已消费消息滑出窗口（Node win.slice(consumed)）。
                    if let Ok(mut p) = pipe.lock()
                        && let Some(w) = p.windows.get_mut(key)
                    {
                        let cut = consumed.min(w.len());
                        w.drain(0..cut);
                    }
                    // ⑦ 阈值链式研究（Node inferenceThresholds + autoResearch）：
                    // 候选 count 命中档位且超水位即接着考究——busy 不释放，串行。
                    if auto_research {
                        let due = {
                            let file =
                                queqiao::slang_store::slang_file(&queqiao::paths::queqiao_home());
                            queqiao::slang_store::load(&file)
                                .map(|entries| {
                                    queqiao_core::slang::research_due(&entries, &thresholds)
                                })
                                .unwrap_or_default()
                        };
                        if !due.is_empty() {
                            let file =
                                queqiao::slang_store::slang_file(&queqiao::paths::queqiao_home());
                            let entries = queqiao::slang_store::load(&file).unwrap_or_default();
                            let refs: Vec<_> =
                                entries.iter().filter(|e| due.contains(&e.id)).collect();
                            let prompt = queqiao_core::slang::build_research_prompt(&refs);
                            queqiao::logging::log(&format!(
                                "[slang] {} 个候选命中研究阈值（{:?}），链式考究",
                                refs.len(),
                                thresholds
                            ));
                            run_slang_research(
                                pipe,
                                learner,
                                prompt,
                                refs.len(),
                                reconnect,
                                slang_busy,
                            )
                            .await;
                            // run_slang_research 自带收尾释放，链式到此结束。
                            return;
                        }
                    }
                }
                Err(e) => {
                    queqiao::logging::log(&format!("[slang] 提取入库失败（{key}）：{e}"));
                }
            }
        }
        Ok(_) => {
            queqiao::logging::log(&format!("[slang] 提取回合为空（{key}），保留窗口稍后再试"));
        }
        Err(_) => {
            queqiao::logging::log(&format!(
                "[slang] 提取回合超时 120s（{key}），保留窗口稍后再试"
            ));
        }
    }
    release_slang_pipe(pipe, slang_busy);
}

/// 一次联网研究任务（Node runSlangResearch）：复用学习会话与回合观察机制；
/// 仅 confirmed=true 的结果写回释义/来源并记水位（status 不动——转正仍须
/// 管理员确认，RULES 红线）。任何失败保留候选（下次阈值再研究）。
async fn run_slang_research(
    pipe: &std::sync::Arc<std::sync::Mutex<SlangPipeline>>,
    learner: &std::sync::Arc<std::sync::Mutex<queqiao::session_manager::SessionManager>>,
    prompt: String,
    candidate_count: usize,
    reconnect: &std::sync::Arc<tokio::sync::Notify>,
    slang_busy: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    const LEARNER_KEY: &str = "slang-learner";
    let ensure = {
        let learner = learner.clone();
        tokio::task::spawn_blocking(move || {
            let mut m = learner.lock().map_err(|e| e.to_string())?;
            m.ensure_session(LEARNER_KEY)
        })
        .await
        .unwrap_or_else(|e| Err(format!("join：{e}")))
    };
    let session_id = match ensure {
        Ok(sid) => sid,
        Err(e) => {
            queqiao::logging::log(&format!("[slang] 研究会话不可用，跳过：{e}"));
            release_slang_pipe(pipe, slang_busy);
            return;
        }
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if let Ok(mut p) = pipe.lock() {
        p.watch = Some(SlangWatch {
            session_id: session_id.clone(),
            collector: queqiao_dsh::turn::TurnCollector::new(),
            done: Some(tx),
        });
    }
    reconnect.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let delivered = {
        let learner = learner.clone();
        let prompt = prompt.clone();
        tokio::task::spawn_blocking(move || {
            let mut m = learner.lock().map_err(|e| e.to_string())?;
            m.deliver_prompt(LEARNER_KEY, &prompt)
        })
        .await
        .unwrap_or_else(|e| Err(format!("join：{e}")))
    };
    if let Err(e) = delivered {
        queqiao::logging::log(&format!("[slang] 研究 prompt 投递失败：{e}"));
        release_slang_pipe(pipe, slang_busy);
        return;
    }
    // 联网考究含搜索+抓取，窗口放宽到 180s。
    match tokio::time::timeout(std::time::Duration::from_secs(180), rx).await {
        Ok(Ok(turn)) if !turn.text.trim().is_empty() => {
            let results = queqiao_core::slang::parse_research_json(&turn.text);
            let home = queqiao::paths::queqiao_home();
            let stored = tokio::task::spawn_blocking(move || {
                let file = queqiao::slang_store::slang_file(&home);
                let mut entries = queqiao::slang_store::load(&file)?;
                let now_iso = queqiao::logging::local_timestamp().unwrap_or_default();
                let applied = queqiao_core::slang::apply_research(&mut entries, &results, &now_iso);
                queqiao::slang_store::save(&file, entries)?;
                Ok::<usize, String>(applied)
            })
            .await
            .unwrap_or_else(|e| Err(format!("join：{e}")));
            match stored {
                Ok(applied) => {
                    queqiao::logging::log(&format!(
                        "[slang] 研究完成：{candidate_count} 个候选考究，{applied} 条写回释义（待管理员确认）"
                    ));
                }
                Err(e) => {
                    queqiao::logging::log(&format!("[slang] 研究入库失败：{e}"));
                }
            }
        }
        Ok(_) => {
            queqiao::logging::log("[slang] 研究回合为空，保留候选稍后再试");
        }
        Err(_) => {
            queqiao::logging::log("[slang] 研究回合超时 180s，保留候选稍后再试");
        }
    }
    release_slang_pipe(pipe, slang_busy);
}

/// 收尾：清回合观察 + 释放串行闸（任何路径都会走到这里或提前调用）。
fn release_slang_pipe(
    pipe: &std::sync::Arc<std::sync::Mutex<SlangPipeline>>,
    slang_busy: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    if let Ok(mut p) = pipe.lock() {
        p.watch = None;
    }
    slang_busy.store(false, std::sync::atomic::Ordering::SeqCst);
}

async fn run(setup: Setup) {
    let mut cfg = setup.cfg;
    // 主循环心跳/in-flight 观测（WS 任务与 ToolApiState 共享，须最先构造）。
    let watch = queqiao::watch::WatchState::shared();
    let ws_url = setup.ws_url;
    let dsh_arc = setup.dsh;
    let sessions_arc = setup.sessions;
    let onebot_http = setup.onebot_http;
    let social_arc = setup.social;
    let slang_learner = setup.slang_learner;
    // ── 黑话自动提取管线（Node slangWindows + slangTaskChain 语义）──────────
    // 共享给主循环（喂窗口/收回合事件）与提取任务；busy 串行防并发写库。
    let slang_pipe = std::sync::Arc::new(std::sync::Mutex::new(SlangPipeline::default()));
    let slang_busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // 专属浏览器（懒启动；闲置看门狗按配置分钟数自动关）。
    let browser_arc = queqiao::browser::new_browser();
    browser_arc.start_idle_watcher(cfg.browser.idle_close_min);
    // 手动送研究（控制台端点 → 主循环派发）通道。
    let (slang_research_tx, mut slang_research_rx) =
        tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
    let stream = EventStream::connect(&ws_url, &setup.ws_token)
        .await
        .expect("OneBot WS 连接失败（token 失效？重跑或检查 per-account 配置）");
    queqiao::logging::log(&format!("OneBot WS 已连接 {ws_url}"));
    let social_for_stream = social_arc.clone();
    // 收语音 ASR 上下文（模型可后下载——在场性每条语音重探）。
    let asr_ctx = AsrCtx::new(&cfg);
    let onebot_for_asr = onebot_http.clone();
    let social_for_asr = social_arc.clone();
    let watch_for_asr = watch.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<BridgeEvent>(256);
    // 供消息处理闭包内联调度的捕获集（schedule_asr_if_any 的宏形态太绕，
    // 用局部闭包变量经线程局部不可行——改为直接捕获进 async 任务）。
    let asr_dispatcher = (asr_ctx, onebot_for_asr, social_for_asr, watch_for_asr);
    let ws_url_rc = ws_url.clone();
    let ws_token_rc = setup.ws_token.clone();
    let (asr_ctx, onebot_for_asr, social_for_asr, watch_for_asr) = asr_dispatcher;
    // 语音转写调度（闭包形态——捕获上面四个共享件；无语音/未启用时零开销）。
    let schedule_asr_if_any = {
        let ctx = asr_ctx.clone();
        let onebot = onebot_for_asr.clone();
        let social = social_for_asr.clone();
        let watch = watch_for_asr.clone();
        move |body: &MessageBody, key: &str, message_id: &str| {
            let voices = extract_voices(body);
            if !voices.is_empty() && ctx.0.enabled {
                schedule_voice_transcription(
                    &ctx, &onebot, &social, &watch, key, message_id, voices,
                );
            }
        }
    };
    // ── 启动补拉（离线消息回填）：仅在 WS 首次连接成功后执行一次 ──────────
    // 停机窗口（机器关机/SnowLuma 下线）里群里的消息桥物理上收不到——
    // 启动后按水位对账 get_group_msg_history，缺口消息回填 recent+unread
    // 并以 MessageArrived 推进决策循环（详见 backfill 模块注释）。
    {
        let social = social_arc.clone();
        let onebot = onebot_http.clone();
        let self_uin = setup.self_uin;
        let groups: Vec<u64> = cfg.allow.groups.clone();
        let tx_for_backfill = tx.clone();
        tokio::task::spawn_blocking(move || {
            run_startup_backfill(social, onebot, groups, self_uin, &tx_for_backfill)
        });
    }
    tokio::spawn(async move {
        let mut stream = stream;
        let social = social_for_stream;
        // 断连重连：recv_event 返回 None 即 WS 断开——曾就此静默退出任务，
        // 桥变植物人（控制台活着、消息无人收；2026-10-24 真机 SnowLuma
        // 抖动断链，此后所有消息石沉大海且无任何日志）。5s 起退避重连，
        // 翻倍封顶 60s，恢复为止。
        loop {
            // keepalive 版：空闲 120s 主动 ping 探活，半开连接（NAT 超时/
            // 断网无 close 帧）30s 无回音即断定走重连——否则 recv 永久
            // pending，桥活着但收不到任何消息且零日志。
            while let Some(event) = stream.recv_event_keepalive().await {
                let bridged = match event {
                    Ok(OneBotEvent::GroupMessage(m)) if !m.sent_by_self => {
                        let key = format!("group:{}", m.group_id);
                        let mut incoming = queqiao_core::action::IncomingMessage {
                            key: key.clone(),
                            seq: 0, // seq 由持久水位分配（见下方 append_message）
                            message_id: m.message_id.to_string(),
                            sender: m.sender.card.clone().unwrap_or(m.sender.nickname.clone()),
                            user_id: m.user_id.to_string(),
                            text: extract_text_with_voice_placeholder(&m.message),
                            is_self: m.sent_by_self,
                            at_me: at_self(&m.message),
                            reply_to_me: false,
                            time_ms: now_ms(),
                        };
                        incoming.seq = social
                            .lock()
                            .map(|mut s| s.append_message(&key, &incoming, now_ms()))
                            .unwrap_or(0);
                        if !incoming.is_self {
                            queqiao::logging::activity(&format!(
                                "{key} 消息入库：{}（{}）",
                                incoming.sender,
                                incoming.text.chars().take(60).collect::<String>()
                            ));
                        }
                        schedule_asr_if_any(&m.message, &key, &incoming.message_id);
                        Some(BridgeEvent::MessageArrived(Box::new(incoming)))
                    }
                    Ok(OneBotEvent::PrivateMessage(m)) if !m.sent_by_self => {
                        let key = format!("private:{}", m.user_id);
                        let mut incoming = queqiao_core::action::IncomingMessage {
                            key: key.clone(),
                            seq: 0,
                            message_id: m.message_id.to_string(),
                            sender: m.sender.nickname.clone(),
                            user_id: m.user_id.to_string(),
                            text: extract_text_with_voice_placeholder(&m.message),
                            is_self: m.sent_by_self,
                            at_me: false,
                            reply_to_me: false,
                            time_ms: now_ms(),
                        };
                        incoming.seq = social
                            .lock()
                            .map(|mut s| s.append_message(&key, &incoming, now_ms()))
                            .unwrap_or(0);
                        schedule_asr_if_any(&m.message, &key, &incoming.message_id);
                        Some(BridgeEvent::MessageArrived(Box::new(incoming)))
                    }
                    Ok(OneBotEvent::GroupPoke {
                        group_id, user_id, ..
                    }) => {
                        Some(BridgeEvent::PokeArrived {
                            key: Some(format!("group:{group_id}")),
                            user_id,
                            target_is_self: true, // 简化：拍一拍触发不区分目标
                        })
                    }
                    Ok(OneBotEvent::Heartbeat { good, .. }) => {
                        Some(BridgeEvent::UpstreamHeartbeat { good })
                    }
                    _ => None,
                };
                if let Some(event) = bridged
                    && tx.send(event).await.is_err()
                {
                    // 决策循环已退出（run 结束）——重连无意义，任务随之收尾。
                    return;
                }
            }
            queqiao::logging::log("OneBot WS 断开——退避重连中");
            let mut backoff_secs = 5u64;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
                match EventStream::connect(&ws_url_rc, &ws_token_rc).await {
                    Ok(s) => {
                        stream = s;
                        queqiao::logging::log("OneBot WS 已重连");
                        break;
                    }
                    Err(e) => {
                        queqiao::logging::log(&format!(
                            "OneBot WS 重连失败（{e}）——{}s 后再试",
                            backoff_secs.min(60) * 2
                        ));
                        backoff_secs = (backoff_secs * 2).min(60);
                    }
                }
            }
        }
    });

    // ── 决策循环：事件 + 定时器推进 → 动作 ───────────────────────────────────
    let mut orchestrator = Orchestrator::new(DecideRules {
        batch_window_ms: cfg.social_v2.wake.batch_window_ms,
        max_wake_per_minute: cfg.social_v2.wake.max_wake_per_minute,
        max_wake_per_hour: cfg.social_v2.wake.max_wake_per_hour,
        no_action_limit: cfg.social_v2.wake.no_action_limit,
        turn_lease_ms: 30 * 60_000,
        pending_fallback_ms: 35 * 60_000,
        history_trim_cooldown_ms: 10 * 60_000,
        history_trim_resend_ms: 3_000,
        proactive: queqiao_core::runtime::ProactiveRules {
            enabled: cfg.social_v2.proactive.enabled,
            check_min_ms: cfg.social_v2.proactive.check_interval_min_ms,
            check_max_ms: cfg.social_v2.proactive.check_interval_max_ms,
            idle_threshold_ms: cfg.social_v2.proactive.idle_threshold_ms,
            probability: cfg.social_v2.proactive.probability,
        },
    });
    // 白名单里的会话预注册（生产形状：allow 列表）；deny 黑名单一票否决
    // （同 allow+deny 冲突时 deny 生效——Node allowed() 语义）。注册后立即
    // apply 持久 wakeConfig——AI 上次自主设置的触发条件真正进运行时判定
    // （此前只落盘不生效）。
    for group in &cfg.allow.groups {
        let key = format!("group:{group}");
        if !cfg.conversation_allowed(&key) {
            continue;
        }
        orchestrator.ensure_session(
            &key,
            TriggerRules {
                keywords: cfg.social_v2.wake.recommended_keywords.clone(),
                ..Default::default()
            },
        );
        if let Some(wc) = social_arc
            .lock()
            .ok()
            .and_then(|s| s.conversation(&key).map(|st| st.wake_config.clone()))
        {
            orchestrator.apply_wake_config(&key, &wc);
        }
    }
    for user in &cfg.allow.private {
        let key = format!("private:{user}");
        if !cfg.conversation_allowed(&key) {
            continue;
        }
        orchestrator.ensure_session(
            &key,
            TriggerRules {
                keywords: cfg.social_v2.wake.recommended_keywords.clone(),
                ..Default::default()
            },
        );
        if let Some(wc) = social_arc
            .lock()
            .ok()
            .and_then(|s| s.conversation(&key).map(|st| st.wake_config.clone()))
        {
            orchestrator.apply_wake_config(&key, &wc);
        }
    }

    // ── DSH mux 事件流任务：信封 → BridgeEvent（回合生命周期回流决策）──────
    // 结构：连接 → follow 全部现有映射 → 信封转发；断连退避重连。新会话的
    // follow 通过 Notify 信号重连实现（重连重放全部 desired——MuxSession 契约，
    // 事件不丢）。
    let (mux_env_tx, mut mux_env_rx) =
        tokio::sync::mpsc::channel::<queqiao_dsh::mux::MuxEnvelope>(256);
    // mux 断连通知（mux 任务 → 主循环）：主循环持有 orchestrator，断连
    // 需清进行中回合态（残留 turn/prompt_in_flight 令会话永久 busy 吞
    // 唤醒——2026-10-31 真机事故）。
    let (mux_down_tx, mut mux_down_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let reconnect = std::sync::Arc::new(tokio::sync::Notify::new());
    {
        let dsh = dsh_arc.clone();
        let sessions = sessions_arc.clone();
        let slang_learner_mux = slang_learner.clone();
        let env_tx = mux_env_tx.clone();
        let mux_down_tx = mux_down_tx.clone();
        let reconnect = reconnect.clone();
        // DSH 基址重探测的起点（config 值）；DSH 重启端口漂移时 mux 失败
        // 路径触发 switch_if_drifted 切换共享 client——桥不再需要重启跟随。
        let cfg_dsh_base = cfg.dsh.base_url.clone();
        tokio::spawn(async move {
            loop {
                let dsh_clone = dsh.clone();
                let cookie = tokio::task::spawn_blocking(move || {
                    dsh_clone
                        .lock()
                        .ok()
                        .and_then(|mut c| c.ensure_auth(now_ms()).ok())
                })
                .await
                .ok()
                .flatten();
                let Some(cookie) = cookie else {
                    // 静默循环是观测黑洞：mux 掉线后 UI 一切"正常"而事件永远
                    // 不来（2026-10-25 真机排查靠 netstat 反推）。鉴权失败也
                    // 可能是 DSH 漂移（旧地址连不上）——先重探测再退避。
                    queqiao::logging::log("DSH mux 鉴权失败——重探测 DSH 基址");
                    switch_if_drifted(&dsh, &cfg_dsh_base).await;
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    continue;
                };
                let base = dsh
                    .lock()
                    .map(|c| c.base_url().to_owned())
                    .unwrap_or_default();
                let ws = match queqiao_dsh::ws::tungstenite::TungsteniteWs::connect(&base, &cookie)
                    .await
                {
                    Ok(ws) => ws,
                    Err(e) => {
                        queqiao::logging::log(&format!(
                            "DSH mux WS 连接失败（{base}，{e}）——重探测 DSH 基址"
                        ));
                        switch_if_drifted(&dsh, &cfg_dsh_base).await;
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                        continue;
                    }
                };
                let mut desired: HashSet<String> = sessions
                    .lock()
                    .map(|m| m.mappings().values().cloned().collect())
                    .unwrap_or_default();
                // 黑话学习会话（独立管理器）一并 follow——否则其回合事件永远
                // 收不到，提取观察必超时。
                if let Some(learner) = slang_learner_mux.as_ref().and_then(|l| l.lock().ok()) {
                    desired.extend(learner.mappings().values().cloned());
                }
                queqiao::logging::log(&format!(
                    "DSH mux 已连接 {base}（follow {} 个会话）",
                    desired.len()
                ));
                let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(8);
                let runner = queqiao_dsh::ws::MuxRunner::new(ws, desired, env_tx.clone(), cmd_rx);
                let mut handle = tokio::spawn(runner.run());
                tokio::select! {
                    _ = &mut handle => {
                        // 断连：退避后重连（鉴权由 outcome 无效时 ensure_auth 重铸）。
                        queqiao::logging::log("DSH mux 断连——3s 后重连");
                        let _ = mux_down_tx.send(());
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }                    _ = reconnect.notified() => {
                        // 新会话映射出现：短暂等待写盘后重连重放全部 desired。
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                }
            }
        });
    }

    // 工具 API 宿主 + 控制台（同端口 3100；配置热更经 ConsoleState 共享）。
    let console_state = std::sync::Arc::new(queqiao::console::ConsoleState {
        config_path: queqiao::paths::config_path(),
        current: std::sync::Mutex::new(cfg.clone()),
        first_run: std::sync::atomic::AtomicBool::new(false),
    });
    // 自动更新通道：启动异步检测与控制台「检查更新」按钮共用（oneshot
    // 只能被 poll 一次——经 mpsc 转发避免 select! 多分支重 poll 的 panic）。
    let (update_tx, mut update_rx) = tokio::sync::mpsc::channel::<update::ReleaseInfo>(1);
    // 下载就绪回报：下载在独立任务跑（单次 300s×主备 3+3 重试最坏半小时，
    // 不能内联 await 主循环），就绪/失败经此通道汇回。
    let (update_staged_tx, mut update_staged_rx) =
        tokio::sync::mpsc::channel::<Result<std::path::PathBuf, String>>(1);
    // 当前日记回合（写入日期 + 唤醒素材块）：主循环触发时置、write-diary
    // 提交成功后清；Executor 与工具端点共享（Node diaryPendingDate 语义）。
    let diary_pending = std::sync::Arc::new(std::sync::Mutex::new(None::<(String, String)>));
    let review_pending = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    // 调度请求通道：发送端点/唤醒配置 → 主循环排定时器（回复检查、有限
    // 潜水闹钟、主动等待取消——定时器轮在主循环，工具端点经通道转交）。
    let (sched_tx, mut sched_rx) =
        tokio::sync::mpsc::unbounded_channel::<queqiao::orchestrator::SchedReq>();
    // 长期记忆库（M7-2）：工具面与唤醒注入共享一份；磁盘库 open 失败降级
    // 内存库（长期面空转不阻塞其它链路——与三 store 容忍哲学一致）。
    let ltm_arc = std::sync::Arc::new(std::sync::Mutex::new(
        queqiao::longterm_store::open(&queqiao::longterm_store::db_path())
            .unwrap_or_else(|| rusqlite::Connection::open_in_memory().expect("内存库失败")),
    ));
    // 管理员跨会话动态启动回填（表为空才做）：从 social-v2 近 7 天消息重建
    // 管理员互动，避免部署后要等管理员下一次发言才生效（锁序 social → longterm，
    // 与唤醒组装层一致）。
    {
        let n = social_arc
            .lock()
            .ok()
            .and_then(|social| {
                ltm_arc.lock().ok().map(|conn| {
                    queqiao::owner_activity::backfill_from_recent_messages(
                        &conn,
                        &social,
                        cfg.owner_qq.map(|o| o.0),
                        now_ms(),
                    )
                })
            })
            .unwrap_or(0);
        if n > 0 {
            queqiao::logging::log(&format!(
                "[owner-activity] 启动回填 {n} 条管理员跨会话互动（近 7 天）"
            ));
        }
    }
    // 长期记忆语义检索（M7 二期）：模型下载/加载在后台线程，不阻塞启动；
    // 就绪后给缺失向量的旧条目补 embedding。关闭开关则完全不触碰模型。
    if cfg.social_v2.longterm.semantic {
        let endpoint = cfg.social_v2.longterm.hf_endpoint.clone();
        let ltm = ltm_arc.clone();
        tokio::task::spawn_blocking(move || match queqiao::embedding::prewarm(&endpoint) {
            Ok(()) => {
                let n = ltm
                    .lock()
                    .ok()
                    .map(|c| queqiao::longterm_store::backfill_embeddings(&c))
                    .unwrap_or(0);
                if n > 0 {
                    queqiao::logging::log(&format!("[semantic] 启动回填 {n} 条长期记忆向量"));
                }
            }
            Err(e) => queqiao::logging::log(&format!(
                "[semantic] 本地 embedding 不可用，长期检索降级关键词：{e}"
            )),
        });
    }
    {
        let social = social_arc.clone();
        let cfg_clone = cfg.clone();
        let onebot = onebot_http.clone();
        let port = cfg_clone.console_port;
        let console_token = cfg_clone.console_token.clone();
        let state = std::sync::Arc::new(queqiao::tools_api::ToolApiState {
            social,
            onebot,
            cfg: cfg_clone,
            update_tx: update_tx.clone(),
            dsh: dsh_arc.clone(),
            sessions: sessions_arc.clone(),
            feedback_times: std::sync::Mutex::new(std::collections::HashMap::new()),
            slang_busy: slang_busy.clone(),
            slang_research_tx: slang_research_tx.clone(),
            browser: browser_arc.clone(),
            diary_pending: diary_pending.clone(),
            sched_tx: sched_tx.clone(),
            watch: watch.clone(),
            console: Some(console_state.clone()),
            // 长期记忆库（M7-2）：磁盘库 open 失败降级内存库（长期面空转
            // 不阻塞其它链路——与三 store 容忍哲学一致）。
            longterm: ltm_arc.clone(),
        });
        let console = console_state.clone();
        tokio::spawn(async move {
            // serve 永不返回才是常态；退出（Err/panic 恢复）必须落文件日志——
            // 只 eprintln 的话客户端崩溃路径读不到，3100 静默消失无从排查
            // （2026-10-25 真机：serve 死后 TCP 连接还挂着，日志零痕迹）。
            let r = queqiao::tools_api::serve(state, port, &console_token, Some(console)).await;
            queqiao::logging::log(&format!("工具 API 已退出（{r:?}）——控制台端口将不再响应"));
        });
    }
    println!(
        "控制台：http://127.0.0.1:{} （设置与状态，配置改动保存即热生效）",
        cfg.console_port
    );

    // 启动查一次 + 之后每小时轮询（长跑不重启的桥也能发现新版）；失败静默；
    // 控制台手动检查经同一通道汇入。tag 去重防轮询重复触发下载。
    // autoUpdate=false（热更即时生效——每轮重读）则只休眠不检查：升级
    // 完全交给客户端「检查更新」手动路径。
    {
        tokio::spawn(async move {
            let mut sent_tag = String::new();
            loop {
                let auto = tokio::task::spawn_blocking(|| {
                    std::fs::read_to_string(queqiao::paths::config_path())
                        .ok()
                        .and_then(|t| {
                            serde_json::from_str::<serde_json::Value>(
                                t.trim_start_matches('\u{feff}'),
                            )
                            .ok()
                        })
                        .and_then(|v| v.get("autoUpdate").and_then(|b| b.as_bool()))
                        .unwrap_or(true)
                })
                .await
                .unwrap_or(true);
                if auto {
                    let current = env!("CARGO_PKG_VERSION");
                    let checked =
                        tokio::task::spawn_blocking(move || update::check_latest(current))
                            .await
                            .ok()
                            .and_then(|r| r.ok())
                            .flatten();
                    if let Some(rel) = checked
                        && rel.tag != sent_tag
                    {
                        sent_tag = rel.tag.clone();
                        let _ = update_tx.send(rel).await;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
    }

    println!(
        "决策循环启动（{} 个会话在册）— Ctrl+C 退出",
        orchestrator.session_keys().len()
    );
    let mut rng_seed = 0x2545F4914F6CDD1Du64;
    let mut rng = move || {
        // xorshift64*——决策层随机源（无需密码学质量）。
        rng_seed ^= rng_seed << 13;
        rng_seed ^= rng_seed >> 7;
        rng_seed ^= rng_seed << 17;
        ((rng_seed.wrapping_mul(0x2545F4914F6CDD1Du64)) >> 11) as f64 / (1u64 << 53) as f64
    };
    // 主动冒泡检查环：启动时全量排程一次，之后由 ProactiveCheck 触发自重排维持
    // （Node 模式进入时 scheduleProactiveCheckV2 全量排程语义）。
    orchestrator.schedule_proactive_checks(now_ms(), &mut rng);
    queqiao::logging::log(&format!(
        "主动检查环已排程（{} 个会话，间隔 {}~{}min，概率 {:.2}）",
        orchestrator.session_keys().len(),
        cfg.social_v2.proactive.check_interval_min_ms / 60_000,
        cfg.social_v2.proactive.check_interval_max_ms / 60_000,
        cfg.social_v2.proactive.probability
    ));
    // 有限潜水闹钟启动恢复：持久 wake_config.sleep_until 未过期的在册会话
    // 重排 SleepUntil（Node 仅新建会话时重排、重启即丢闹钟——AI 设的「N 小时
    // 后叫我」随桥重启蒸发；此处补上）。已过期的跳过：几小时前的旧闹钟再响
    // 只会莫名其妙，群里有动静自然走触发器。
    {
        let now = now_ms();
        let keys = orchestrator.session_keys();
        let mut restored = 0u32;
        for key in keys {
            let until = social_arc
                .lock()
                .ok()
                .and_then(|s| {
                    s.conversation(&key)
                        .and_then(|st| st.wake_config.sleep_until)
                })
                .filter(|u| *u > now);
            if let Some(until) = until {
                orchestrator.set_sleep_timer(&key, Some(until), now);
                restored += 1;
            }
        }
        if restored > 0 {
            queqiao::logging::log(&format!("已恢复 {restored} 个有限潜水闹钟"));
        }
    }
    // (apply bat, 就绪时刻 ms)：等空闲应用；超 30 分钟仍忙则强制应用——
    // 群聊持续活跃时"等空闲"可能永远等不到（2026-11-01 真机：新版就绪后
    // 用户点检查更新只看到撞锁"失败"）。强制断的回合：桥侧状态已即时落盘，
    // 回合运行时态重启即清，无丢失。
    const UPDATE_STAGED_FORCE_MS: u64 = 30 * 60_000;
    let mut pending_update: Option<(std::path::PathBuf, u64)> = None;
    let mut config_file = ConfigFile::load(&queqiao::paths::config_path()).unwrap_or_else(|_| {
        ConfigFile::load(&queqiao::paths::config_path()).expect("config 重新加载失败")
    });
    let mut last_tick = now_ms();
    // 日记调度状态（Node scheduleDiaryV2：60s 一拍轮询 + 启动补写一次性检查；
    // last_tried_at 是跨会话全局冷却锚点，与 core 判定同生命周期）。
    let boot_ms = now_ms();
    let mut diary_last_poll = 0u64;
    let mut review_last_poll = 0u64;
    let mut diary_last_tried_at = 0u64;
    let mut diary_catchup_done = false;
    let executor = Executor {
        sessions: sessions_arc.clone(),
        reconnect: reconnect.clone(),
        social: social_arc.clone(),
        wake_cfg: WakePromptConfig {
            pre_sleep_ms: cfg.social_v2.wake.pre_sleep_wait_ms,
            reply_quiet_ms: cfg.social_v2.wait.default_quiet_ms,
            reply_remaining_ms: cfg.social_v2.wait.default_quiet_ms,
        },
        sticker: cfg.social_v2.sticker.clone(),
        slang: cfg.slang.clone(),
        diary_pending: diary_pending.clone(),
        review_pending: review_pending.clone(),
        onebot: onebot_http.clone(),
        watch: watch.clone(),
        longterm: ltm_arc.clone(),
        owner_qq: cfg.owner_qq.map(|o| o.0),
    };
    loop {
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(500));
        tokio::select! {
            maybe_event = rx.recv() => {
                let Some(event) = maybe_event else { break };
                let now = now_ms();
                // 动态会话注册（allowAllWhenEmpty=true 且 allow 两表皆空时，
                // 首条消息到达即注册——deny 命中仍拒；固定白名单模式下新键
                // 不在册，on_event 自然忽略）。
                {
                    let ev_key = match &event {
                        queqiao_core::action::BridgeEvent::MessageArrived(m) => Some(m.key.clone()),
                        queqiao_core::action::BridgeEvent::PokeArrived { key, .. } => key.clone(),
                        _ => None,
                    };
                    if let Some(k) = ev_key
                        && orchestrator.session(&k).is_none()
                        && cfg.conversation_allowed(&k)
                    {
                        orchestrator.ensure_session(
                            &k,
                            TriggerRules {
                                keywords: cfg.social_v2.wake.recommended_keywords.clone(),
                                ..Default::default()
                            },
                        );
                        if let Some(wc) = social_arc
                            .lock()
                            .ok()
                            .and_then(|s| s.conversation(&k).map(|st| st.wake_config.clone()))
                        {
                            orchestrator.apply_wake_config(&k, &wc);
                        }
                        orchestrator.schedule_proactive_check(&k, now, &mut rng);
                        queqiao::logging::log(&format!("动态注册会话 {k}（allowAllWhenEmpty）"));
                    }
                }
                // 管理员跨会话动态（长期记忆扩展）：任何会话（含未在册群）里
                // 管理员的消息都记一笔——owner 私聊唤醒时注入【管理员跨会话
                // 动态】，修「群里聊过、私聊却说没理你」的跨会话盲区。
                if let queqiao_core::action::BridgeEvent::MessageArrived(msg) = &event
                    && let Ok(conn) = ltm_arc.lock()
                {
                    queqiao::owner_activity::record_owner_message(
                        &conn,
                        &msg.key,
                        &msg.user_id,
                        cfg.owner_qq.map(|o| o.0),
                        &msg.text,
                        msg.time_ms,
                    );
                }
                // 黑话窗口喂入与提取触发（Node feedSlangWindow +
                // maybeQueueSlangExtraction；群友普通消息才进窗口）。
                if let queqiao_core::action::BridgeEvent::MessageArrived(msg) = &event {
                    maybe_slang_extract(
                        &slang_pipe,
                        &slang_learner,
                        &cfg.slang,
                        msg,
                        now,
                        &reconnect,
                        &slang_busy,
                    )
                    .await;
                }
                let actions = orchestrator.on_event(event, now, &mut rng);
                executor.execute_capped(actions, now).await;
                let tick_actions = orchestrator.advance(now_ms(), &mut rng);
                executor.execute_capped(tick_actions, now_ms()).await;
                sync_dirty(&orchestrator, &social_arc);
            }
            _ = mux_down_rx.recv() => {
                // mux 断连：进行中回合的事件流随连接断掉（turn/end 不会再到），
                // 残留回合态令会话永久 busy、吞掉之后一切唤醒（2026-10-31
                // 真机：DSH 重启后 AI 对所有消息无反应且无任何日志）。
                orchestrator.on_mux_disconnect();
            }
            maybe_envelope = mux_env_rx.recv() => {
                // mux 信封 → 回合生命周期事件（sessionId 反查会话键）。
                // 诊断日志（2026-10-25 mux 零事件排查留）：零"事件到达"即
                // mux.rs 帧解析层问题；有到达无后续即决策/回查映射问题。
                if let Some(queqiao_dsh::mux::MuxEnvelope::SessionEvent {
                    session_id, event,
                }) = &maybe_envelope
                {
                    queqiao::logging::log(&format!(
                        "mux 事件到达：{} @ {}",
                        event.get("type").and_then(|v| v.as_str()).unwrap_or("?"),
                        session_id
                    ));
                    // 黑话学习会话回合事件 → 在册观察者收集（在桥接转换前；
                    // 学习会话无 QQ 映射，正常链路本会丢弃）。turn/start 必须先
                    // 于投递注册观察，否则回合文本收不齐。
                    if let Ok(mut sp) = slang_pipe.lock()
                        && let Some(w) = sp
                            .watch
                            .as_mut()
                            .filter(|w| &w.session_id == session_id)
                        && let Some(turn_end) = w.collector.push(event)
                        && let Some(done) = w.done.take()
                    {
                        let _ = done.send(turn_end);
                    }
                }
                if let Some(event) = maybe_envelope
                    .and_then(|envelope| bridge_mux_envelope(&executor.sessions, envelope))
                {
                    let now = now_ms();
                    let actions = orchestrator.on_event(event, now, &mut rng);
                    executor.execute_capped(actions, now).await;
                }
            }
            update = update_rx.recv() => {
                // 检测到新版本：显示更新内容 → 下载在独立任务（不阻塞主循环
                // ——单次下载 300s 超时 × 主备源 3+3 重试最坏半小时，内联 await
                // 期间 diary/热更/消息全停）；就绪后经通道回报应用。
                // （循环内的输出一律走 logging::log——裸 println 在客户端管道断裂时
                // 写失败即 panic，曾致桥无痕死亡。）
                if let Some(rel) = update {
                    queqiao::logging::log(&format!("发现新版本 {}（当前 {}）", rel.tag, env!("CARGO_PKG_VERSION")));
                    for line in rel.notes.lines().take(30) {
                        queqiao::logging::log(&format!("│ {line}"));
                    }
                    let home = queqiao::paths::queqiao_home();
                    let watch = watch.clone();
                    let tx = update_staged_tx.clone();
                    tokio::spawn(async move {
                        watch.begin("download", &rel.tag);
                        let r = tokio::task::spawn_blocking({
                            let rel = rel.clone();
                            move || {
                                let staging = update::stage_update(&rel, &home, "bridge")?;
                                update::write_apply_bat(&staging, &home, false)
                            }
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                        watch.end("download");
                        let _ = tx.send(r).await;
                    });
                }
            }
            staged = update_staged_rx.recv() => {
                // 下载任务回报：就绪挂起待空闲应用；失败本次跳过。
                if let Some(r) = staged {
                    match r {
                        Ok(bat) => {
                            queqiao::logging::log("[update] 新版已就绪，等待会话空闲后自动应用并重启…");
                            pending_update = Some((bat, now_ms()));
                        }
                        Err(e) => queqiao::logging::log(&format!("[update] 下载/准备失败（本次跳过，下次启动重试）：{e}")),
                    }
                }
            }
            maybe_research = slang_research_rx.recv() => {
                // 控制台「送研究」：候选批量送学习会话联网考究（ids 空 = 全部候选）。
                let Some(ids) = maybe_research else { continue };
                if slang_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    queqiao::logging::log("[slang] 提取/研究进行中，跳过手动研究请求");
                    continue;
                }
                let home = queqiao::paths::queqiao_home();
                let picked = tokio::task::spawn_blocking(move || {
                    let file = queqiao::slang_store::slang_file(&home);
                    queqiao::slang_store::load(&file).map(|entries| {
                        entries
                            .iter()
                            .filter(|e| {
                                e.status == "candidate"
                                    && (ids.is_empty() || ids.contains(&e.id))
                            })
                            .map(|e| e.id.clone())
                            .collect::<Vec<_>>()
                    })
                })
                .await
                .unwrap_or_else(|e| Err(format!("join：{e}")));
                let targets = match picked {
                    Ok(t) if !t.is_empty() => t,
                    Ok(_) => {
                        queqiao::logging::log("[slang] 没有可研究的候选词条");
                        slang_busy.store(false, std::sync::atomic::Ordering::SeqCst);
                        continue;
                    }
                    Err(e) => {
                        queqiao::logging::log(&format!("[slang] 词库读取失败：{e}"));
                        slang_busy.store(false, std::sync::atomic::Ordering::SeqCst);
                        continue;
                    }
                };
                let home = queqiao::paths::queqiao_home();
                let count = targets.len();
                let prompt = tokio::task::spawn_blocking(move || {
                    let file = queqiao::slang_store::slang_file(&home);
                    let entries = queqiao::slang_store::load(&file).unwrap_or_default();
                    let refs: Vec<_> = entries
                        .iter()
                        .filter(|e| targets.contains(&e.id))
                        .collect();
                    queqiao_core::slang::build_research_prompt(&refs)
                })
                .await
                .unwrap_or_default();
                queqiao::logging::log(&format!(
                    "[slang] 控制台手动送研究：{count} 个候选"
                ));
                let pipe = slang_pipe.clone();
                let busy = slang_busy.clone();
                let learner = slang_learner.clone();
                let reconnect_arc = reconnect.clone();
                tokio::spawn(async move {
                    let Some(learner) = learner else {
                        queqiao::logging::log("[slang] 学习会话不可用，研究未执行");
                        busy.store(false, std::sync::atomic::Ordering::SeqCst);
                        return;
                    };
                    run_slang_research(
                        &pipe,
                        &learner,
                        prompt,
                        count,
                        &reconnect_arc,
                        &busy,
                    )
                    .await;
                });
            }
            maybe_sched = sched_rx.recv() => {
                // 工具端点的调度请求：回复检查 / 有限潜水闹钟 / 主动等待取消。
                // （这些端点无 Orchestrator 访问权，Node 版直接在 handler 里挂
                // 定时器，Rust 的定时器轮在这里所以经通道转交。）
                let Some(req) = maybe_sched else { continue };
                let now = now_ms();
                match req {
                    queqiao::orchestrator::SchedReq::ReplyCheck { key } => {
                        let keys = orchestrator.session_keys();
                        if !keys.contains(&key) {
                            // 动态注册会话首报：补注册后定时器才有归属。
                            orchestrator.ensure_session(
                                &key,
                                queqiao_core::triggers::TriggerRules {
                                    keywords: config_file
                                        .config()
                                        .social_v2
                                        .wake
                                        .recommended_keywords
                                        .clone(),
                                    ..Default::default()
                                },
                            );
                        }
                        let base = config_file.config().social_v2.auto_reply_check_ms;
                        let delay = social_arc
                            .lock()
                            .map(|s| {
                                queqiao::orchestrator::reply_check_delay(&s, &key, base, now)
                            })
                            .unwrap_or(base.max(1000));
                        orchestrator.schedule_reply_check(&key, delay, now);
                    }
                    queqiao::orchestrator::SchedReq::WakeConfig { key, sleep_until } => {
                        // AI 已主动设置新配置：取消回复检查（Node 5114），
                        // 并按落盘后的最终值重排/取消有限潜水闹钟（5115）。
                        orchestrator.cancel_timer(&key, queqiao_core::action::TimerKind::ReplyCheck);
                        orchestrator.set_sleep_timer(&key, sleep_until, now);
                        // 新 triggers 即时进运行时判定（此前只落盘不生效——
                        // AI 改「触发：@/关键词」实际从不改变行为）。
                        if let Some(wc) = social_arc
                            .lock()
                            .ok()
                            .and_then(|s| s.conversation(&key).map(|st| st.wake_config.clone()))
                        {
                            orchestrator.apply_wake_config(&key, &wc);
                        }
                        match sleep_until {
                            Some(until) => {
                                let remain = until.saturating_sub(now) / 1000;
                                queqiao::logging::log(&format!(
                                    "已设置有限潜水定时器 {key}，剩余 {remain}s"
                                ));
                            }
                            None => {
                                queqiao::logging::log(&format!("已取消有限潜水定时器 {key}"));
                            }
                        }
                    }
                    queqiao::orchestrator::SchedReq::WaitStarted { key } => {
                        // AI 正在主动等待：取消回复检查避免等待结束后又补一刀。
                        orchestrator.cancel_timer(&key, queqiao_core::action::TimerKind::ReplyCheck);
                    }
                }
            }
            _ = timeout => {
                watch.beat();
                let now = now_ms();
                let actions = orchestrator.advance(now, &mut rng);
                executor.execute_capped(actions, now).await;
                sync_dirty(&orchestrator, &social_arc);
                // ── 日记三路径调度（Node scheduleDiaryV2：60s 轮询 + 启动补写）──
                // core 的 diary 纯函数回答「该不该写」，节奏、宿主挑选与投递在
                // 这里编排（跨会话全局状态，不挂单会话运行时）。
                if now.saturating_sub(diary_last_poll) >= queqiao_core::runtime::DIARY_TICK_MS {
                    diary_last_poll = now;
                    let dcfg = config_file.config().social_v2.diary.clone();
                    let paused = social_arc.lock().map(|s| s.paused()).unwrap_or(false);
                    if dcfg.enabled && !paused {
                        let entries = queqiao_core::diary::parse_diary(
                            &std::fs::read_to_string(queqiao::paths::diary_path())
                                .unwrap_or_default(),
                        );
                        let now_l = now_local();
                        let today_key = queqiao::diary_sched::today_diary_key(now_l);
                        let mut fire: Option<(String, &str)> = None;
                        // 启动补写（一次性，启动 10 分钟后——DSH/SnowLuma 就绪缓冲）：
                        // 昨晚关机错过定点、今早补昨天。
                        if !diary_catchup_done && now.saturating_sub(boot_ms) >= 10 * 60_000 {
                            diary_catchup_done = true;
                            let count = social_arc
                                .lock()
                                .map(|s| {
                                    queqiao::diary_sched::activity_count_since(
                                        &s,
                                        now.saturating_sub(48 * 3_600_000),
                                    )
                                })
                                .unwrap_or(0);
                            match queqiao_core::diary::diary_catchup_decision(
                                now_l.date,
                                count,
                                &entries,
                            ) {
                                queqiao_core::diary::DiaryCatchup::Yesterday { date } => {
                                    fire = Some((date, "catchup"));
                                }
                                queqiao_core::diary::DiaryCatchup::None => {
                                    queqiao::logging::log("日记：无需补写（昨天无活动或已写过）");
                                }
                            }
                        }
                        if fire.is_none() {
                            // 常规三路径之二：23 点定点 / 18 点后安静满 quiet_ms 提前。
                            let input = queqiao_core::diary::DiaryTickInput {
                                now_ms: now,
                                now_local: now_l,
                                last_activity_at: social_arc
                                    .lock()
                                    .map(|s| queqiao::diary_sched::global_last_activity(&s))
                                    .unwrap_or(0),
                                written_today: entries.iter().any(|e| e.date == today_key),
                                last_tried_at: diary_last_tried_at,
                                retry_cooldown_ms: 3_600_000,
                                hour: dcfg.hour,
                                not_before_hour: dcfg.not_before_hour,
                                quiet_ms: dcfg.quiet_ms,
                            };
                            if let queqiao_core::diary::DiaryTickDecision::Write(mode) =
                                queqiao_core::diary::diary_tick_decision(&input)
                            {
                                let label = match mode {
                                    queqiao_core::diary::DiaryTickMode::Scheduled => "scheduled",
                                    queqiao_core::diary::DiaryTickMode::Quiet => "quiet",
                                };
                                fire = Some((today_key.clone(), label));
                            }
                        }
                        if let Some((date_key, label)) = fire {
                            // 无论后面成败先记尝试（冷却防宿主繁忙时每分钟重撞）。
                            diary_last_tried_at = now;
                            let keys = orchestrator.session_keys();
                            let host = social_arc
                                .lock()
                                .ok()
                                .and_then(|s| queqiao::diary_sched::pick_diary_host(&s, &keys, now));
                            match host {
                                None => {
                                    queqiao::logging::log("日记：没有任何会话活动，跳过");
                                }
                                Some(host)
                                    if orchestrator
                                        .session(&host)
                                        .is_some_and(|rt| rt.is_busy()) =>
                                {
                                    queqiao::logging::log(&format!(
                                        "日记：宿主会话 {host} 繁忙，稍后再试"
                                    ));
                                }
                                Some(host) => {
                                    let material = social_arc
                                        .lock()
                                        .ok()
                                        .map(|s| {
                                            queqiao::diary_sched::build_diary_material(
                                                &s,
                                                &keys,
                                                &entries,
                                                Some(&date_key),
                                                &today_key,
                                                now,
                                                now_l,
                                            )
                                        })
                                        .unwrap_or_default();
                                    *diary_pending.lock().unwrap() =
                                        Some((date_key.clone(), material));
                                    queqiao::logging::log(&format!(
                                        "日记触发（{label}，宿主 {host}，目标 {date_key}）"
                                    ));
                                    executor
                                        .execute_capped(
                                            vec![BridgeAction::SendPrompt {
                                                key: host,
                                                reason: format!("diary:{label}"),
                                            }],
                                            now,
                                        )
                                        .await;
                                }
                            }
                        }
                    }
                }
                // 周期复盘（M7-1，core::review 判定 + review_sched 素材）：
                // 到期 + 白天窗口 + 全局安静 → 宿主（最活跃会话）触发复盘回合。
                // fire 即记 lastReviewAt（低频任务宁缺勿重：宿主繁忙/投递失败
                // 都等下个周期，不做分钟级重试）。
                if now.saturating_sub(review_last_poll) >= queqiao_core::runtime::DIARY_TICK_MS {
                    review_last_poll = now;
                    let rcfg = config_file.config().social_v2.review.clone();
                    let paused = social_arc.lock().map(|s| s.paused()).unwrap_or(false);
                    if rcfg.enabled && !paused {
                        let input = queqiao_core::review::ReviewTickInput {
                            now_ms: now,
                            last_review_at: queqiao::review_sched::load_last_review_at(),
                            last_activity_at: social_arc
                                .lock()
                                .map(|s| queqiao::diary_sched::global_last_activity(&s))
                                .unwrap_or(0),
                            now_local_hour: now_local().hour,
                            not_before_hour: rcfg.not_before_hour,
                            not_after_hour: rcfg.not_after_hour,
                            quiet_ms: rcfg.quiet_ms,
                            interval_ms: rcfg.interval_days * 86_400_000,
                        };
                        if queqiao_core::review::review_due(&input) {
                            queqiao::review_sched::save_last_review_at(now);
                            let keys = orchestrator.session_keys();
                            let host = social_arc.lock().ok().and_then(|s| {
                                queqiao::diary_sched::pick_diary_host(&s, &keys, now)
                            });
                            match host {
                                None => {
                                    queqiao::logging::log("复盘：没有任何会话活动，跳过本周期");
                                }
                                Some(host)
                                    if orchestrator
                                        .session(&host)
                                        .is_some_and(|rt| rt.is_busy()) =>
                                {
                                    queqiao::logging::log(&format!(
                                        "复盘：宿主会话 {host} 繁忙，本周期跳过"
                                    ));
                                }
                                Some(host) => {
                                    let material = social_arc.lock().ok().map(|s| {
                                        queqiao::review_sched::build_review_material(
                                            &queqiao::paths::queqiao_home(),
                                            &s,
                                            &host,
                                        )
                                    });
                                    *review_pending.lock().unwrap() = material;
                                    queqiao::logging::log(&format!(
                                        "复盘触发（宿主 {host}，周期 {} 天）",
                                        rcfg.interval_days
                                    ));
                                    executor
                                        .execute_capped(
                                            vec![BridgeAction::SendPrompt {
                                                key: host,
                                                reason: "review".into(),
                                            }],
                                            now,
                                        )
                                        .await;
                                }
                            }
                        }
                    }
                }
                // 配置热更：UI 保存 → mtime 变化 → 重载进 ConsoleState（坏配置保留旧值）。
                if now.saturating_sub(last_tick) > 5_000 {
                    last_tick = now;
                    if config_file.reload_if_changed().unwrap_or(false) {
                        let fresh = config_file.config().clone();
                        let mut cur = console_state.current.lock().unwrap();
                        if *cur != fresh {
                            let wake_changed = queqiao::orchestrator::wake_recommend_fingerprint(
                                &fresh.social_v2.wake,
                            ) != queqiao::orchestrator::wake_recommend_fingerprint(
                                &cfg.social_v2.wake,
                            );
                            *cur = fresh.clone();
                            drop(cur);
                            // 运行循环消费的 cfg 同步换新——此前只更新
                            // console_state（UI 可见），conversation_allowed
                            // 等判定仍用启动快照：UI 加白名单后动态注册
                            // 恒拒、需重启桥才生效（2026-10-31 真机踩过）。
                            cfg = fresh;
                            queqiao::logging::log("[config] 热更生效（UI 保存的配置已应用）");
                            // 模型钉选同步热更：set_dsh_model 的文档承诺「config
                            // 热更时调用」，但此前唯一调用点在启动 discover——
                            // 运行中改 dsh.provider/model 只进 ConsoleState（UI
                            // 可见），SessionManager 仍持启动快照的空值=不钉，
                            // 会话重建回落 DSH 默认模型（v0.5.5 真机：钉选写入
                            // config 后新回合仍未见 selectModel，重启才生效）。
                            {
                                let d = cfg.dsh.clone();
                                if let Ok(mut m) = sessions_arc.lock() {
                                    m.set_dsh_model(&d.provider, &d.model, &d.reasoning_effort);
                                }
                            }
                            // 设置页唤醒推荐段变化 → 回写全部会话（管理员
                            // 保存即接管：覆盖 AI 自主调整，重置为推荐模板；
                            // speaker_ids 与计数类字段保留）。无关字段变化
                            // （改个路径/开关）不触发、不打搅 AI 的自主配置。
                            if wake_changed {
                                let wcfg = cfg.social_v2.wake.clone();
                                let mut n = 0;
                                if let Ok(mut store) = social_arc.lock() {
                                    for key in orchestrator.session_keys() {
                                        let st = store.conversation_mut(&key);
                                        let speakers =
                                            std::mem::take(&mut st.wake_config.triggers.speaker_ids);
                                        let kept = st.wake_config.clone();
                                        let mut next =
                                            queqiao::orchestrator::recommended_wake(&wcfg, speakers);
                                        next.last_wake_at = kept.last_wake_at;
                                        next.wake_count = kept.wake_count;
                                        next.no_action_count = kept.no_action_count;
                                        next.first_quiet_wake_at = kept.first_quiet_wake_at;
                                        next.confirmed_at = kept.confirmed_at;
                                        next.confirmed_by = kept.confirmed_by;
                                        next.batch_window_ms = kept.batch_window_ms;
                                        st.wake_config = next;
                                        orchestrator.apply_wake_config(&key, &st.wake_config);
                                        n += 1;
                                    }
                                    if n > 0 {
                                        store.save();
                                        queqiao::logging::log(&format!(
                                            "[config] 唤醒推荐配置已回写 {n} 个会话（覆盖 AI 自主调整）"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                // 更新已就绪且全体空闲（无回合、无在途 prompt、无待发窗口）→ 应用并重启。
                if let Some((bat, staged_at)) = pending_update.take() {
                    let busy = orchestrator.session_keys().iter().any(|k| {
                        orchestrator.session(k).is_some_and(|rt| rt.is_busy())
                    });
                    let force = now_ms().saturating_sub(staged_at) > UPDATE_STAGED_FORCE_MS;
                    if !busy || force {
                        if busy {
                            queqiao::logging::log(
                                "[update] 新版就绪超 30 分钟仍会话繁忙，强制应用更新（进行中回合状态已落盘，重启后恢复）",
                            );
                        } else {
                            println!("[update] 会话空闲，应用更新并重启…");
                        }
                        if let Err(e) = queqiao::update::spawn_apply_bat(&bat) {
                            queqiao::logging::log(&format!(
                                "[update] apply 脚本启动失败：{e}——请手动运行 {bat:?}"
                            ));
                        }
                        break;
                    }
                    pending_update = Some((bat, staged_at));
                }
            }
        }
    }
}

/// 决策脏会话回写持久态（wake_times/noAction 等）并落盘。
fn sync_dirty(
    orchestrator: &Orchestrator,
    social: &std::sync::Arc<std::sync::Mutex<queqiao::social_store::SocialStore>>,
) {
    let mut store = social.lock().unwrap();
    for key in orchestrator.session_keys() {
        if let Some(rt) = orchestrator.session(&key) {
            store.sync_runtime(&key, rt);
        }
    }
    store.save();
}

// ── 收语音 ASR（Node voice-asr.js 的调度层）──────────────────────────────────

/// 转写上下文（run() 构造一次，WS 读循环与转写任务共享）。
#[derive(Clone)]
struct AsrCtx(std::sync::Arc<AsrCtxInner>);

struct AsrCtxInner {
    enabled: bool,
    model_dir: std::path::PathBuf,
    /// SnowLuma homeDir——get_record 本地路径兜底的前缀边界（学 Node
    /// isSafeLocalMediaPath：realpath 逃逸 homeDir 的路径不读）。
    snowluma_home: String,
    ffmpeg_path: String,
    /// 识别器懒加载缓存（模型可后下载——每次语音消息重探在场性）。
    engine: std::sync::Mutex<Option<std::sync::Arc<queqiao_media::asr::AsrEngine>>>,
    /// 识别串行闸（CPU 密集，学 Node 串行队列——并发语音排队不互相拖慢）。
    gate: std::sync::Mutex<()>,
    load_failed_logged: std::sync::atomic::AtomicBool,
}

impl AsrCtx {
    fn new(cfg: &queqiao::config::Config) -> Self {
        let model_dir = if cfg.social_v2.voice.asr_model_dir.is_empty() {
            queqiao::paths::queqiao_home()
                .join("asr-model")
                .join("paraformer-zh")
        } else {
            std::path::PathBuf::from(&cfg.social_v2.voice.asr_model_dir)
        };
        Self(std::sync::Arc::new(AsrCtxInner {
            enabled: cfg.social_v2.voice.asr_enabled,
            model_dir,
            snowluma_home: cfg.snowluma.home_dir.clone(),
            ffmpeg_path: cfg.social_v2.voice.ffmpeg_path.clone(),
            engine: std::sync::Mutex::new(None),
            gate: std::sync::Mutex::new(()),
            load_failed_logged: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    /// 懒加载取引擎（模型不在场返回 None——Node 语义：开关开但缺模型自动
    /// 降级回占位，不报错误）。
    fn engine(&self) -> Option<std::sync::Arc<queqiao_media::asr::AsrEngine>> {
        let mut g = self.0.engine.lock().unwrap();
        if let Some(e) = g.as_ref() {
            return Some(e.clone());
        }
        if !queqiao_media::asr::model_files_present(&self.0.model_dir) {
            return None;
        }
        match queqiao_media::asr::AsrEngine::load(&self.0.model_dir) {
            Ok(e) => {
                let e = std::sync::Arc::new(e);
                *g = Some(e.clone());
                queqiao::logging::log(&format!("ASR 引擎已加载（{}）", self.0.model_dir.display()));
                Some(e)
            }
            Err(err) => {
                if !self
                    .0
                    .load_failed_logged
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    queqiao::logging::log(&format!("ASR 模型加载失败（此后静默）：{err}"));
                }
                None
            }
        }
    }
}

/// 转写调度：异步回填不阻塞收消息（AI 唤醒可能先于转写完成——Node 同款）。
/// 120s 总帽防取字节/解码卡死拖累后台线程。
fn schedule_voice_transcription(
    ctx: &AsrCtx,
    onebot: &OneBotHttpClient,
    social: &std::sync::Arc<std::sync::Mutex<queqiao::social_store::SocialStore>>,
    watch: &std::sync::Arc<queqiao::watch::WatchState>,
    key: &str,
    message_id: &str,
    voices: Vec<VoiceRef>,
) {
    let ctx = ctx.clone();
    let onebot = onebot.clone();
    let social = social.clone();
    let watch = watch.clone();
    let key = key.to_string();
    let message_id = message_id.to_string();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(120), async {
            tokio::task::spawn_blocking(move || {
                transcribe_voice(&ctx, &onebot, &social, &watch, &key, &message_id, &voices)
            })
            .await
        })
        .await;
    });
}

/// 串行闸内的完整转写（全程 blocking 线程）。
fn transcribe_voice(
    ctx: &AsrCtx,
    onebot: &OneBotHttpClient,
    social: &std::sync::Arc<std::sync::Mutex<queqiao::social_store::SocialStore>>,
    watch: &std::sync::Arc<queqiao::watch::WatchState>,
    key: &str,
    message_id: &str,
    voices: &[VoiceRef],
) {
    let Some(engine) = ctx.engine() else { return };
    let _gate = ctx.0.gate.lock().unwrap();
    watch.begin("asr", &format!("{key}:{message_id}"));
    let result = (|| -> Result<String, String> {
        let mut texts = Vec::new();
        for v in voices {
            let bytes = fetch_voice_bytes(v, onebot, &ctx.0.snowluma_home)?;
            let samples = match queqiao_media::decode::decode_to_16k(&bytes) {
                Ok(s) => s,
                Err(queqiao_media::decode::DecodeError::NeedFfmpeg) => {
                    ffmpeg_to_16k(&bytes, &ctx.0.ffmpeg_path)?
                }
                Err(queqiao_media::decode::DecodeError::Empty) => return Err("语音字节过短".into()),
                Err(queqiao_media::decode::DecodeError::Failed(e)) => return Err(e),
            };
            // 180s 限额（Node MAX_VOICE_SECONDS）。
            if samples.len() as u64 / 16_000 > 180 {
                return Err("语音超 180s 限额".into());
            }
            let t = engine.transcribe(&samples);
            if !t.is_empty() {
                texts.push(t);
            }
        }
        if texts.is_empty() {
            return Err("识别结果为空（静音或不可辨）".into());
        }
        Ok(texts.join(" "))
    })();
    watch.end("asr");
    match result {
        Ok(text) => {
            let merged = format!("[语音] {text}");
            let hit = social
                .lock()
                .map(|mut s| s.update_message_text(key, message_id, &merged))
                .unwrap_or(false);
            if hit {
                queqiao::logging::activity(&format!(
                    "{key} 语音转写回填：{}",
                    text.chars().take(60).collect::<String>()
                ));
            }
        }
        Err(e) => {
            queqiao::logging::activity(&format!("{key} 语音转写失败（保持占位）：{e}"));
        }
    }
}

/// 语音字节三路获取（Node fetchOneBotVoiceBytes 的修正版：URL 直抓**不做**
/// 图片魔数校验——Node 版把语音字节错拒的真 bug 不复刻）：段 url 直抓 →
/// get_record 的 url → get_record 的 file 本地路径（限 SnowLuma homeDir 内）。
fn fetch_voice_bytes(
    v: &VoiceRef,
    onebot: &OneBotHttpClient,
    snowluma_home: &str,
) -> Result<Vec<u8>, String> {
    const MAX_BYTES: usize = 16 * 1024 * 1024;
    let http_get = |url: &str| -> Result<Vec<u8>, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        let b = client
            .get(url)
            .send()
            .map_err(|e| format!("语音 URL 抓取失败：{e}"))?
            .error_for_status()
            .map_err(|e| format!("语音 URL 响应异常：{e}"))?
            .bytes()
            .map_err(|e| e.to_string())?;
        if b.len() > MAX_BYTES {
            return Err(format!("语音超 16MB 限额（{}B）", b.len()));
        }
        Ok(b.to_vec())
    };
    if !v.url.is_empty()
        && let Ok(b) = http_get(&v.url)
    {
        return Ok(b);
    }
    let info = onebot
        .get_record(&v.file)
        .map_err(|e| format!("get_record：{e}"))?;
    if let Some(url) = info.get("url").and_then(serde_json::Value::as_str)
        && !url.is_empty()
        && let Ok(b) = http_get(url)
    {
        return Ok(b);
    }
    if let Some(f) = info.get("file").and_then(serde_json::Value::as_str)
        && !f.is_empty()
        && let Ok(p) = std::fs::canonicalize(f)
        && p.starts_with(
            std::fs::canonicalize(snowluma_home)
                .unwrap_or_else(|_| std::path::PathBuf::from(snowluma_home)),
        )
        && let Ok(b) = std::fs::read(&p)
        && b.len() <= MAX_BYTES
    {
        return Ok(b);
    }
    Err("语音字节三路获取全失败".into())
}

/// ffmpeg 兜底（AMR/MP3 等长尾格式）：临时文件中转避免 stdin/stdout 双向
/// 管道死锁（16MB 边写边读对撞的窗口真实存在）；ffmpeg 缺席时该路失败。
fn ffmpeg_to_16k(bytes: &[u8], ffmpeg_cfg: &str) -> Result<Vec<f32>, String> {
    let exe = if !ffmpeg_cfg.is_empty() {
        ffmpeg_cfg.to_string()
    } else {
        std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_string())
    };
    let tmp = queqiao::paths::queqiao_home()
        .join("state")
        .join(format!("asr-in-{}.bin", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("临时文件写入失败：{e}"))?;
    let out = std::process::Command::new(&exe)
        .arg("-i")
        .arg(&tmp)
        .args(["-ar", "16000", "-ac", "1", "-f", "s16le", "pipe:1"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    let _ = std::fs::remove_file(&tmp);
    let out =
        out.map_err(|e| format!("ffmpeg 启动失败（装 ffmpeg 或配置 voice.ffmpegPath）：{e}"))?;
    if !out.status.success() {
        return Err("ffmpeg 转码失败".into());
    }
    Ok(queqiao_media::decode::pcm_s16le_to_f32(&out.stdout))
}

/// mux 信封 → 回合生命周期事件（sessionId 反查会话键；未映射会话丢弃）。
fn bridge_mux_envelope(
    sessions: &std::sync::Arc<std::sync::Mutex<queqiao::session_manager::SessionManager>>,
    envelope: queqiao_dsh::mux::MuxEnvelope,
) -> Option<BridgeEvent> {
    let queqiao_dsh::mux::MuxEnvelope::SessionEvent { session_id, event } = envelope else {
        return None;
    };
    let key = sessions
        .lock()
        .ok()
        .and_then(|m| m.key_of_session(&session_id))?;
    let event_type = event
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    match event_type {
        "turn/start" => Some(BridgeEvent::TurnStarted { key, session_id }),
        "turn/end" => {
            // reason 含 error 视为失败回合（退配额路径）；其余（stop/正常收尾）为成功。
            let reason = event
                .get("data")
                .and_then(|d| d.get("reason"))
                .and_then(|r| r.as_str())
                .unwrap_or_default();
            let ok = !reason.to_ascii_lowercase().contains("error");
            Some(BridgeEvent::TurnEnded {
                key,
                session_id,
                ok,
                // 原文透传给决策层——413 历史超限判定在 core（is_history_limit_error）。
                error_text: (!ok).then(|| reason.to_string()),
            })
        }
        // 其余帧（assistant/message、tool/*…）刷新租约心跳。
        _ => Some(BridgeEvent::TurnBeat { key, session_id }),
    }
}

/// 动作执行器：SendPrompt 真实投递（spawn_blocking——reqwest 约束），
/// 新建会话后通知 mux 重连 follow；Log 直通 stdout。
struct Executor {
    sessions: std::sync::Arc<std::sync::Mutex<queqiao::session_manager::SessionManager>>,
    reconnect: std::sync::Arc<tokio::sync::Notify>,
    social: std::sync::Arc<std::sync::Mutex<queqiao::social_store::SocialStore>>,
    wake_cfg: WakePromptConfig,
    sticker: queqiao::config::StickerConfig,
    slang: queqiao::config::SlangConfig,
    /// 日记回合素材（diary:* 唤醒时从锁定态取出拼进 prompt）。
    diary_pending: std::sync::Arc<std::sync::Mutex<Option<(String, String)>>>,
    /// 复盘回合素材（review 唤醒时取出拼进 prompt——M7-1 周期复盘）。
    review_pending: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// 错误亮群友的出站通道（core 在 agent 回合失败且重试耗尽时产出
    /// SendMessage——此前只有 println 占位，群友对出错无感知）。
    onebot: OneBotHttpClient,
    /// 投递段 in-flight 打点（health/diagnostics 暴露）。
    watch: std::sync::Arc<queqiao::watch::WatchState>,
    /// 长期记忆库（M7-2：唤醒 prompt 注入计数索引行用）。
    longterm: std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    /// ownerQQ（管理员跨会话动态注入的会话判定：只有 private:<owner> 才注）。
    owner_qq: Option<u64>,
}

/// 唤醒文本构造参数（配置切片）。
struct WakePromptConfig {
    pre_sleep_ms: u64,
    reply_quiet_ms: u64,
    reply_remaining_ms: u64,
}

impl Executor {
    /// 投递总帽：稳态单次投递 30s 封顶，但新会话/重建链串联多次 HTTP
    ///（401 重试再翻倍）无上限——2026-10-31 卡死 5 分钟的病灶。超时放弃
    /// 本轮剩余动作（正在跑的 spawn_blocking 后台自然完成，回复可能迟到
    /// 不丢），主循环恢复推进（diary/热更/消息接收不再全停）。
    async fn execute_capped(&self, actions: Vec<BridgeAction>, now: u64) {
        const CAP_MS: u64 = 180_000;
        if tokio::time::timeout(
            std::time::Duration::from_millis(CAP_MS),
            self.execute(actions, now),
        )
        .await
        .is_err()
        {
            self.watch.end("deliver");
            queqiao::logging::log(
                "[stall] 投递链超 180s 总帽，本轮剩余动作放弃（后台投递自然完成，AI 回复可能迟到）",
            );
        }
    }

    async fn execute(&self, actions: Vec<BridgeAction>, now: u64) {
        for action in actions {
            match action {
                BridgeAction::SendPrompt { key, reason } => {
                    // 暂停期间不自主冒泡（Node scheduleProactiveCheckV2 的 paused
                    // 门禁）；消息触发的唤醒照常投递——AI 借首次工具 403 安静收尾
                    // 的既有设计不变。
                    if reason == "proactiveCheck"
                        && self.social.lock().map(|s| s.paused()).unwrap_or(false)
                    {
                        queqiao::logging::log(&format!(
                            "SendPrompt {key}（{reason}）已跳过：二代 AI 处于暂停"
                        ));
                        continue;
                    }
                    self.watch.begin("deliver", &key);
                    // 完整唤醒文本：从持久态组装上下文（agentToken/未读/最近消息/唤醒摘要）。
                    let ctx = {
                        let mut social = self.social.lock().unwrap();
                        let token = social.ensure_agent_token(&key);
                        let st = social.conversation(&key);
                        let last_msg = st
                            .and_then(|s| s.recent_messages.iter().rev().find(|m| !m.is_self))
                            .map(|m| {
                                (
                                    m.sender.clone(),
                                    m.text.chars().take(30).collect::<String>(),
                                )
                            });
                        let last_unfinished = st
                            .and_then(|s| s.recent_messages.iter().rev().find(|m| !m.is_self))
                            .map(|m| queqiao_core::v2_wait::looks_like_unfinished(&m.text))
                            .unwrap_or(false);
                        let unread = st.map(|s| s.unread.len()).unwrap_or(0);
                        let wc = st.map(|s| s.wake_config.clone()).unwrap_or_default();
                        let mode = if wc.mode == "active" {
                            "活跃"
                        } else {
                            "潜水"
                        };
                        let timing = if wc.infinite {
                            "无限".to_owned()
                        } else {
                            "有限".to_owned()
                        };
                        let mut triggers = Vec::new();
                        if wc.triggers.at_mention {
                            triggers.push("@");
                        }
                        if wc.triggers.name_mention {
                            triggers.push("名字");
                        }
                        if !wc.triggers.keywords.is_empty() {
                            triggers.push("关键词");
                        }
                        if wc.triggers.question {
                            triggers.push("提问");
                        }
                        if wc.triggers.poke {
                            triggers.push("拍一拍");
                        }
                        if wc.triggers.any_message {
                            triggers.push("任意消息");
                        }
                        let summary = if triggers.is_empty() {
                            format!("{mode}，{timing}")
                        } else {
                            format!("{mode}，{timing}；触发：{}", triggers.join("/"))
                        };
                        queqiao::prompt::PromptContext {
                            key: key.clone(),
                            // 当前角色（current-role.json，perConv 覆盖全局）——
                            // 唤醒 prompt 只注角色名一行，全文卡由 qq_get_prompt 查。
                            role_name: queqiao::role_card_store::current_role_name(
                                &queqiao::paths::queqiao_home(),
                                &key,
                            )
                            .unwrap_or_default(),
                            agent_token: token,
                            unread_count: unread,
                            last_message: last_msg,
                            last_unfinished,
                            last_ai_reply_min_ago: None,
                            // 静默墓碑：连击 ≥2 次时注入【静默记录】行（阈值与
                            // 文案在 prompt 构造层），组装层只传计数与跨度。
                            quiet_wake_streak: if wc.no_action_count >= 2
                                && wc.first_quiet_wake_at > 0
                            {
                                Some((
                                    wc.no_action_count,
                                    now.saturating_sub(wc.first_quiet_wake_at) / 60_000,
                                ))
                            } else {
                                None
                            },
                            wake_summary: summary,
                            pre_sleep_ms: self.wake_cfg.pre_sleep_ms,
                            reply_quiet_ms: self.wake_cfg.reply_quiet_ms,
                            reply_remaining_ms: self.wake_cfg.reply_remaining_ms,
                        }
                    };
                    // 记忆注入（Node 版 memoryLine 语义：话题/想法/印象随唤醒出现；
                    // 长期记忆（M7-2）只注一行计数索引——token 红线：不因记忆
                    // 扩容回退分层注入，全文走 qq_memory_query category=longterm）。
                    let memory_block = {
                        let social = self.social.lock().unwrap();
                        let ltm_index = self
                            .longterm
                            .lock()
                            .ok()
                            .and_then(|c| {
                                let (t, f, i) = queqiao::longterm_store::count(&c, None);
                                (t + f + i > 0).then_some(format!(
                                    "【长期记忆】{t} 条话题 / {f} 条事实 / {i} 条印象（跨会话永久，qq_memory_query category=longterm 查全文）\n\n"
                                ))
                            })
                            .unwrap_or_default();
                        social
                            .conversation(&key)
                            .map(|st| {
                                let now = now_ms();
                                let block = queqiao::memory::format_memory(st, now);
                                let combined = format!("{ltm_index}{block}");
                                if combined.trim().is_empty() {
                                    String::new()
                                } else {
                                    format!(
                                        "{combined}

"
                                    )
                                }
                            })
                            .unwrap_or_default()
                    };
                    // 管理员跨会话动态（长期记忆扩展）：owner 私聊唤醒时注入
                    // 「管理员在别的会话里也跟你说过话」的索引块——修跨会话盲区
                    //（群里聊过、私聊却按本会话时间线判断成「没理你」）。
                    // 群会话不注入（私聊内容不能带进群）；库不可用静默为空。
                    let owner_block = if self.owner_qq.is_some() {
                        self.longterm
                            .lock()
                            .ok()
                            .map(|conn| {
                                queqiao::owner_activity::build_cross_session_block(
                                    &conn,
                                    &key,
                                    self.owner_qq,
                                    now,
                                )
                            })
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let text = queqiao::prompt::build_wake_prompt(&ctx, &reason);
                    // 表情包块（Node stickerLine 语义：策略提示 + 常用摘要，
                    // 位于记忆块之后；库空或开关关则省略）。
                    let sticker_block = if self.sticker.enabled && self.sticker.include_in_prompt {
                        let home = queqiao::paths::queqiao_home();
                        match queqiao::sticker_store::load(&queqiao::sticker_store::sticker_file(
                            &home,
                        )) {
                            Ok(entries) if !entries.is_empty() => format!(
                                "{}\n{}\n\n",
                                queqiao_core::sticker::build_sticker_strategy_hint(),
                                queqiao_core::sticker::build_sticker_context(
                                    &entries,
                                    self.sticker.prompt_max_stickers
                                )
                            ),
                            _ => String::new(),
                        }
                    } else {
                        String::new()
                    };
                    // 黑话表与当前时间前缀（Node withSlangContext：时间行 + 黑话块
                    // 统一在投递层注入，唤醒 prompt 内不出现第二份）。
                    let slang_block = if self.slang.enabled {
                        let file =
                            queqiao::slang_store::slang_file(&queqiao::paths::queqiao_home());
                        match queqiao::slang_store::load(&file) {
                            Ok(entries) => {
                                let block = queqiao_core::slang::build_context(
                                    &entries,
                                    self.slang.inject_max,
                                );
                                if block.is_empty() {
                                    String::new()
                                } else {
                                    format!(
                                        "{block}

"
                                    )
                                }
                            }
                            Err(e) => {
                                queqiao::logging::log(&format!("[slang] {e}"));
                                String::new()
                            }
                        }
                    } else {
                        String::new()
                    };
                    let time_line = format!(
                        "【当前时间】{}

",
                        now_local_str(now)
                    );
                    // 日记素材块（diary:* 唤醒专属：各会话当天动静 + 近期日记
                    // 锚点 + 补写/常规指引——Node diary prompt 素材段语义；
                    // 触发时随日期锁定一并写入，此处仅拼接）。
                    let diary_block = if reason.starts_with("diary") {
                        self.diary_pending
                            .lock()
                            .ok()
                            .and_then(|p| p.as_ref().map(|(_, m)| m.clone()))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let review_block = if reason == "review" {
                        self.review_pending
                            .lock()
                            .ok()
                            .and_then(|p| p.as_ref().cloned())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let text = format!(
                        "{time_line}{slang_block}{memory_block}{owner_block}{sticker_block}{text}{diary_block}{review_block}"
                    );
                    // 注入体量记账：攒每会话的唤醒 prompt 配比（记忆/骨架孰为大头）。
                    queqiao::logging::log(&format!(
                        "[prompt-size] {key} reason={reason} total={}B memory={}B owner={}B sticker={}B slang={}B",
                        text.len(),
                        memory_block.len(),
                        owner_block.len(),
                        sticker_block.len(),
                        slang_block.len()
                    ));
                    let sessions = self.sessions.clone();
                    let key_for_task = key.clone();
                    let reason_for_log = reason.clone();
                    let reconnect = self.reconnect.clone();
                    let before: HashSet<String> = sessions
                        .lock()
                        .map(|m| m.mappings().keys().cloned().collect())
                        .unwrap_or_default();
                    let result = tokio::task::spawn_blocking(move || {
                        sessions
                            .lock()
                            .map_err(|e| e.to_string())
                            .and_then(|mut m| m.deliver_prompt(&key_for_task, &text))
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    match result {
                        Ok(()) => {
                            queqiao::logging::log(&format!(
                                "SendPrompt {key}（{reason_for_log}）已投递"
                            ));
                            // 投递成功即定格本回合唤醒原因（供主动发言门禁
                            // 判定「本回合是否 proactiveCheck 主动回合」——
                            // last_wake_reason 此前自迁移起是从未写入的死字段）。
                            if let Ok(mut store) = self.social.lock() {
                                store.conversation_mut(&key).last_wake_reason =
                                    Some(reason_for_log.clone());
                                store.save();
                            }
                        }
                        Err(e) => queqiao::logging::log(&format!("SendPrompt {key} 投递失败：{e}")),
                    }
                    // 新会话创建后通知 mux 重连 follow。
                    let after: HashSet<String> = self
                        .sessions
                        .lock()
                        .map(|m| m.mappings().keys().cloned().collect())
                        .unwrap_or_default();
                    if after.len() > before.len() {
                        reconnect.notify_one();
                    }
                    self.watch.end("deliver");
                }
                BridgeAction::SendMessage {
                    key,
                    text,
                    reply_to,
                } => {
                    // 错误亮群友（Node 同款）：agent 出错且重试耗尽时的最后
                    // 兜底提示，让群友知道 AI 这会儿哑了——静默消失最伤信任。
                    let mut segments = vec![queqiao_onebot::segment::text(&text)];
                    if let Some(id) = reply_to {
                        segments.insert(0, queqiao_onebot::segment::reply(id));
                    }
                    let message = queqiao_onebot::segment::message(&segments);
                    let onebot = self.onebot.clone();
                    let key_for_task = key.clone();
                    let text_brief: String = text.chars().take(50).collect();
                    let send = move || {
                        if let Some(group) = key_for_task.strip_prefix("group:") {
                            onebot.send_group_msg(group.parse().unwrap_or(0), &message)
                        } else if let Some(user) = key_for_task.strip_prefix("private:") {
                            onebot.send_private_msg(user.parse().unwrap_or(0), &message)
                        } else {
                            Err(queqiao_onebot::client::OneBotError::Transport(format!(
                                "未知会话键：{key_for_task}"
                            )))
                        }
                    };
                    let result = tokio::task::spawn_blocking(send).await.unwrap_or_else(|e| {
                        Err(queqiao_onebot::client::OneBotError::Transport(
                            e.to_string(),
                        ))
                    });
                    match result {
                        Ok(message_id) => queqiao::logging::log(&format!(
                            "[{now}] 错误提示已发送 {key}（{message_id}）：{text_brief}"
                        )),
                        Err(e) => queqiao::logging::log(&format!(
                            "[{now}] 错误提示发送失败 {key}：{e}（原文：{text_brief}）"
                        )),
                    }
                }
                BridgeAction::RefundWakeTime { key, at } => {
                    println!("[{now}] RefundWakeTime {key} @{at}");
                }
                BridgeAction::RetireSession { key } => {
                    // 413 历史超限退役：桥侧记忆保留，下次投递 fail-closed 重建。
                    if let Ok(mut m) = self.sessions.lock() {
                        m.retire(&key);
                    }
                    queqiao::logging::log(&format!("[{now}] RetireSession {key}（映射已退役）"));
                    // mux follow 的 sessionId 已失效——重连按新映射重建。
                    self.reconnect.notify_one();
                }
                BridgeAction::SaveState => {}
                BridgeAction::Log { message } => {
                    queqiao::logging::log(&message);
                    queqiao::logging::activity(&message);
                }
                BridgeAction::ScheduleTimer { .. } | BridgeAction::CancelTimer { .. } => {
                    // 定时器已在 Orchestrator 内部处理。
                }
            }
        }
    }
}
