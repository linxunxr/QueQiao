# 更新日志（CHANGELOG）

本仓库的版本记录。格式参照 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本遵循语义化版本（SemVer）。

## 版本策略

- **0.x 阶段**：开发中，API 与行为可能随版本变化（SemVer 对 0.x 不要求兼容承诺）；
- **minor（0.2.0、0.3.0 …）**：功能域对齐（如记忆域、工具面补全、控制台与看门狗）；
- **1.0.0 门槛**：M5 真机生产验收达成（关键机制 1~7 真机全踩修齐 + 生产持续运行无回归，2026-11-01 定义改写见 `docs/规格设计.md` §八.3）+ Node 版归档——"可用于生产"的承诺点；生产切换已于 2026-10-23 完成；
- patch（0.1.x…0.3.x）：缺陷修复、文档与小步体验改进（用户反馈驱动的局部补齐，不构成功能域对齐）。

## [0.6.3] - 2026-12-16

### 修复

- **桥把 agent 的失败回合记成成功回合：出错不退配额、不重投、不重建，群里也看不到报错（c064a3c 引入，2026-12-15 真机暴露）**：DSH 的 `turn/end` 事件里，结束原因 `data.reason` 是带 `kind` 的判别联合对象（失败时为 `{"kind":"error","error":{"message","code","status"}}`），而 `bridge_mux_envelope` 把它当字符串读——`as_str()` 对对象返回 `None` 且不报错，成败标志恒为「成功」。于是决策层 `on_turn_ended` 的整个失败分支自 10-22 起在生产里不可达：失败回合不退唤醒配额，503 这类瞬时错误不会退避重投，历史超限不会退役重建，群友看不到「agent 处理出错」；失败回合还因「成功且没动作」被计入无行动次数，误触「收敛唤醒配置」（当天真机两次）。修复：结束原因的判定挪进 `queqiao-dsh` 的 `turn_end_outcome`——`kind == "error"`（或带非空 `error` 成员）才算失败，原文取 `error.message`，缺省依次回退 `error.code` 与整个 reason 的 JSON（下游靠原文判定历史超限与瞬时错误）；`completed`、`max-tokens`、`aborted`、`blocked` 回合确实跑完，仍按成功。测试钉住真机会话 `session-49d192f9` 的两种失败载荷（带 `400: {…}` 包装与纯文本 message）。
- **上下文窗口超限后会话一直卡着**：`is_history_limit_error` 只认 413 的 `chat_history_too_large` / `message_limit`，`context_length_exceeded` 这类报错会落到「把错误原文发进群」，而重投同样超限（当天真机：连续五个唤醒没有产出，DSH 自己的压缩恢复一再失败）。现在增认 `context_length_exceeded`、`exceeds context window`、`context_window_exceeded`（DSH 侧的 `error.code`），与 413 同走「退役 DSH 会话 + 3 秒后重投」，10 分钟冷却防循环，不走瞬时错误重投、也不把原文亮到群里。DSH 平时靠自己压缩恢复溢出，以 error 回合收尾说明恢复已失败，重建是最后出路。

### 升级须知

- 失败回合从此如实处置：agent 出错且既不属于可重试、也不属于历史超限时，群里会出现「⚠️ agent 处理出错：…」。以往版本这类错误是静默的——看到这行提示说明问题一直存在、只是现在显形了，不代表本版引入了新问题。
- 上下文超限且 DSH 自己恢复不了时，该会话会被退役重建：DSH 侧的短期上下文清空重来，桥侧记忆（`memory.db`）、人格、日记保留。
- 这次暴露问题的直接原因不在桥：omniroute 对聚合路由里缺窗口元数据的模型按 200,000 做窗口预检。使用聚合路由（如 `high-availability`）的部署若在 DSH 界面看到 `Input exceeds context window … limit 200000`，先到 omniroute 的「提供者 → 详情 → 可用模型」给对应模型点「上下文窗口覆盖」填上真实窗口（保存即生效，不必重启），卡住的会话不必重建。

### 验证

- 新增测试 10 条：`queqiao_dsh::turn` 6 条（两种真实失败载荷、其余收尾类型、缺省与回退、字符串兼容），`queqiao_core::retry` 3 条与 `runtime` 1 条（上下文超限的判定、不进重试路径、退役 + 3s 重投且不发群消息）。`cargo test` 427 通过 / 0 失败 / 4 忽略；`cargo fmt --all --check` 与两遍 `cargo clippy --all-targets -- -D warnings`（默认特性、特性组合）无告警。
- **未做**：两个修复只在测试里验证，没有装到真实 DSH / omniroute 环境跑过；发版时真机上的失败回合处置仍是旧行为，升级后才会切换。

## [0.6.2] - 2026-12-12

### 修复

- **桥启动失败：状态文件损坏后每次启动必 panic（2026-12-11 蓝屏后真机，连崩四次）**：12-11 18:37 系统蓝屏，重启后 `state/social-v2.json` 成了「长度正常（130509 字节）、内容全 0x00」——`atomic_write_json` 写完临时文件没有落盘就 rename，而 rename 与文件长度是元数据（NTFS 日志秒级提交）、数据还在系统写缓存里，异常断电后就是这个形状。此后桥每次启动都在 discover 里等到 SnowLuma 就绪，随即于 `SocialStore::load` 解析失败处 panic 退出（`state/bridge.log` 留有四条同款 `expected value at line 1 column 1`）。修复两层：①**加载**——新增 `state::load_state_json` 统一读状态文件，解析失败时把坏文件改名隔离为 `<文件名>.corrupt-<时间戳>`（原件留档供取证）、写 `bridge.log` 与 `activity.log`，再按空态继续启动；只有读失败（占用、权限这类成因不明的情况）才上抛。`social-v2.json` 与 `sessions.json` 都改走它。②**落盘**——`atomic_write_json` 在 rename 前补 `sync_all`（130KB 实测落盘中位约 3ms，贴近真实保存节奏下 p99 约 5ms）。
- **桌面客户端看不出桥为什么起不来（三处叠加，2026-12-12 定位）**：①客户端工程自 v0.2.0 起没有 capability，`T.event.listen` 一直被 ACL 拒绝（`plugin:event|listen not allowed by ACL`）——实时日志、桥状态、更新进度三路监听从未生效；应用自定义命令不走 ACL，所以按钮、卡片一切照常，只有事件是死的。②客户端不监视桥子进程退出，崩溃与手动停止在界面上都是「已停止」。③panic 原因只落 `state/bridge.log`，桥一死 `/api/logs/tail` 就拉不到。三者叠加，面板只剩一行「日志回放失败：Failed to fetch」。修复：①新增 `capabilities/default.json`，只授 `core:event:allow-listen` / `allow-unlisten`；②桥进程**自行退出**（panic、自行退出；手动停止不算）时发 `bridge-exit` 事件，面板顶部给出退出码提示（101 即 panic）并指明原因在 `bridge.log`，桥卡片立即落到「已停止」；③桥离线时改由客户端直读 `state/bridge.log` 尾部回放——只有连接级失败才走这条兜底，401 令牌失配这类仍然显形；④事件没有回放，桥在界面加载之前就崩溃的那类（配置读不出来即退、端口绑定失败）靠客户端保留的近期输出（500 行）与退出码，在页面加载时补回。
- **总览页桥卡片恒显「启动中 · 控制台接口未就绪」（c80cb13 引入）**：`components_status` 的探测输出是 `dsh|snowluma|bridge` 三列，解析时写成「homeDir 非空 && 取下一列」——homeDir 为空时 `&&` 短路、没消费 SnowLuma 那一列，桥那一列错位读到 SnowLuma 的 True，桥进程明明已经不在却永远到不了「已停止」。homeDir 已配置的安装不受影响（真机验证用临时目录才暴露）。改为先无条件取完各列再加条件，解析逻辑抽成 `parse_probe_output` 并补测试。

### 安装与文档

- **SnowLuma 转私后的对外表述修订（2026-11-27 完工，随本版发布）**：上游仓库 2026-11-10 起转为非公开、Release 对外 404，没有发行包的新用户此前会在安装第 2 步被 GitHub 的 404 原文中断。`install.ps1` 的下载分支改为先探测官方渠道（`Get-SnowLumaRelease`，15 秒超时），不可达时把 404（上游转私）与网络故障分开提示，并再给一次改指本地发行包目录的机会，仍不行则以明确消息终止——鹊桥不镜像、不分发发行包（授权边界）。README 顶部增上游现状说明、去掉「自动下载」承诺、许可节注明上游链接对未授权访客不可达；包内 `INSTALL-NOTES.txt` 与客户端启动 SnowLuma 失败时的文案同步。
- README 文件布局补 `state/bridge.log`（桥运行日志，2000 行轮转为 `.1`）；`docs/规格设计.md` §六 补「持久态读写约定」。

### 升级须知

- 卡在本问题上的安装，用客户端的「检查更新 → 立即更新」即可——客户端更新不依赖桥在线，换的是桥、MCP、客户端三件。
- 升级后若 `state/` 下出现 `social-v2.json.corrupt-<时间戳>`（或 `sessions.json.corrupt-<时间戳>`），说明原文件已损坏、桥已按空态启动。`social-v2.json` 对应的是各会话的短期上下文（最近消息、未读、唤醒调节状态、潜水模式等），长期记忆 `memory.db`、DSH 会话、人格、日记不受影响；确认不需要留证后可以删除 `.corrupt-*` 文件。
- 以后遇到「桥已停止」，先看总览页运行日志面板——崩溃原因与退出码直接显示在最上面，完整日志在 `state/bridge.log`。

### 验证

- `cargo test` 417 通过 / 0 失败 / 4 忽略；`cargo fmt --all --check` 与两遍 `cargo clippy --all-targets -- -D warnings`（默认特性、特性组合）无告警。
- 真机对照实验（隔离 home + 桩桥 + WebView2 调试口，不触碰安装目录）：0.6.1 客户端监听被拒、无实时日志、无退出提示；本版「桥启动 8 秒后 panic」14 项全过、「界面加载前即退出」11 项全过。
- **未做**：真实 SnowLuma / DSH 环境下的端到端运行；客户端真实下载全程（更新进度回调只在隔离环境里喂数据验证过）；安装器全链（渠道探测分支只做过隔离测试，16/16）。

## [0.6.1] - 2026-11-16

### 修复

- **设置里钉了 `omniroute/high-availability`，实际却跑 `deepseek-account/deepseek-flash`（即 dsv4.1f）：钉选被拒被当成成功（2026-11-16 真机）**：三处叠加才成链——①`DshConfig::normalize_reasoning_effort` 的白名单只有 `off/low/medium/high/max`，加载期把设置页的「不带档位」哨兵 `none` 改写成 `max`（文件里是 none、内存里是 max，`/api/config` 可见），而 `high-availability` 这类聚合路由别名在 DSH 目录里不声明任何思考档位；②DSH `session/selectModel` 先 `resolveCallConfig` 校验档位，带 `max` 直接拒绝（`provider "omniroute" model "high-availability" does not support reasoning effort "max"`）；③`DshClient::call_unary` 只在信封层异常时返回 `Err`，业务拒绝放在 `result.ok=false` 里，而 `ensureChatModel` 只匹配 `Ok(_)`——于是"被拒"记成"已应用"、sig 缓存挡住重试、也不打日志，会话静默跑 DSH 默认模型（默认模型恰为 `deepseek-account/deepseek-flash`，DeepSeek-V4.1-Flash，界面显示 dsv4.1f）。证据链：`state/sessions.json` 映射的 QQ 会话投影 `modelSelection.lastUsed` 与 `session.v4.jsonl.zstd` 的 `request/header.config` 均为 `deepseek-account/deepseek-flash/max`；omniroute `usage_history` 里 API key `dsh` 自 11-15 17:52 后再无调用；`/api/dsh/catalog` 显示 omniroute 组只有 `high-availability`/`code-availability` 且无 `reasoning` 字段。修复：①`none` 留在思考强度白名单（显式空串仍回落 `max`）；②`session/selectModel` 两处调用补 `.and_then(|o| o.unwrap(...))`，业务拒绝回到 `Err`，"不支持档位 → 去档重试"这才真正可达；③`session/prompt` 同款修复，顺带救活原本永不触发的 `not-found` 退役重投分支。测试：新增 `config::tests::reasoning_effort_none_is_preserved`、`session_manager::tests::select_model_business_error_drops_effort_and_retries`（本地假 DSH + 真实 reqwest：首次带 `max` 被拒 → 第二次不带档位 → 按 `.../none` 缓存）、`select_model_none_sends_no_effort_and_caches`（`none` 不带字段 + sig 命中不重复请求）；反向验证：临时还原 ③ 后该用例必失败（断言 `left: 1, right: 2`），证明确实覆盖本 bug。验证：`cargo test -p queqiao --lib` 112 全绿、`cargo clippy -p queqiao --lib --all-targets` 与 `cargo fmt -- --check` 无告警。

## [0.6.0] - 2026-11-15

### 新增

- **长期记忆语义检索（M7 二期，规格 §十二 P3，2026-11-15 落地）**：长期层此前只有关键词 LIKE（`qq_memory_query category=longterm&query=...`），同义改写/近义表述召回不了。本期补齐向量检索：①`state/memory.db` 保持 `longterm_memory` 蒸馏语义不变，新增 sqlite-vec 静态扩展（v0.1.9 内置编译，无外部 DLL）的 `longterm_vec` 虚表（rowid=longterm_memory.id，512 维 float、`distance_metric=cosine`）+ `longterm_meta`（vec_dim 版本位；维度不符自动重建并交启动回填）；②本地 embedding 用 fastembed candle BERT 后端跑 `BAAI/bge-small-zh-v1.5`（512 维、中文小模型、MIT、CPU 推理，不依赖 ONNX Runtime/外部服务）；模型文件由桥自己从 hf-mirror 一次性下载（约 96MB，三个文件带 SHA-256 完整性校验、不符重下一次）落到 `state/semantic-cache/`（hf-hub 0.5 对镜像「Range 请求回 200 全量且无 Content-Range」会报错，故按 hf-hub 缓存布局自铺缓存，之后 fastembed 只读本地、完全离线）；首跑实测「下载+校验+加载」19~25s、缓存命中 0s；③`qq_memory_query category=longterm` 带 `query` 时走语义 KNN（查询侧加 BGE 检索指令前缀）且关键词命中补漏（同 id 去重、总上限 10），语义不可用（模型未就绪/下载失败/开关关）自动降级纯关键词，响应带 `retrieval: semantic|keyword` 标记；④`qq_memory_save_longterm` 保存后异步补向量；启动后台预热模型并回填历史缺失向量（日志 `[semantic]`）；⑤配置 `socialV2.longterm`（`semantic` 默认 true、`hfEndpoint` 默认 `https://hf-mirror.com`）。测试：`longterm_store::vec_semantic_chain` 钉住扩展可用/向量写入删除/KNN 距离序/维度校验/回填名单；`embedding` 无模型返回 Err 不 panic、SHA-256 校验；另用真实模型跑临时探针两条（空缓存首跑下载校验加载成功；query「别给我发 S 赛赛程比分」准确召回「管理员不想要任何电竞/LOL 比赛内容」，同义改写无原词命中）。验证：`cargo test -p queqiao`（lib 112 + 各集成）全绿、`cargo clippy --workspace --all-targets -- -D warnings` 无告警、`cargo fmt --all -- --check` 通过。

### 工程

- 新依赖：`sqlite-vec 0.1.9`（MIT/Apache，C 静态编译）、`fastembed 7.7` + `candle-core 0.11`（Apache-2.0/MIT，纯 Rust CPU 推理；关闭默认 onnx/image 特性，仅 `bert-text` + `hf-hub-rustls-tls`）——不新增运行时 DLL/随包模型，安装包体积不变；模型在首跑后台下载到 state 目录（可删，删后自动重下）。
- 失败降级铁律：embedding/sqlite-vec 任一层不可用，长期记忆查询退关键词、写入退纯文本——语义检索不阻塞主链路（与三 store / longterm_store 容忍哲学一致）。

## [0.5.11] - 2026-11-15

### 新增

- **管理员跨会话动态（长期记忆扩展；2026-11-15 报障「管理员在群里跟 AI 聊过，切到私聊 AI 却说没理你」的根治面）**：episodic 记忆按 `conversationKey` 分域，唤醒注入只读当前会话——管理员在群里互动后切私聊，私聊会话看不到那段互动，主动唤醒会按私聊自己的时间线误判成「一小时没回，看来懒觉是真睡上了」，等于把「在别的会话聊过」误判成「没理你」。修复：`state/memory.db` 新增独立表 `owner_activity`（不动 `longterm_memory` 的蒸馏语义，库本身跨会话跨重启）——管理员在任何会话（含未在白名单的群：事件流能看到的都记）的消息各记一行；管理员近期出现过的会话里 AI 自己的发言也记一行（owner 私聊全记、群会话按「该会话 6h 内出现过管理员消息」窗口，避免群闲聊挤占 600 条滚动窗口）；90 天 / 600 条滚动淘汰。**注入范围严格限定 owner 私聊**（`private:<ownerQQ>`）：唤醒 prompt 注入【管理员跨会话动态】索引块——最近 7 天、≤8 条、逐条 80 字、总长 ≤1200 字，**以管理员发言为锚点**（最近 ≤4 条锚点各带其后 6h 内最多 2 条 AI 回复，整组装载），避免 AI 连刷把管理员原话挤出窗口、块里只剩「你：…」；块头带「别把这个会话没回你误当成没理你」的行为纠偏指引、块尾注明跨会话摘要只在私聊使用不要带到群里；群会话不注入（私聊内容不能带进群）、当前会话事件不注入（本会话近消息/记忆已覆盖）。首次启动表为空时从 social-v2 各会话近 7 天 `recentMessages` 回填一次（重启幂等，部署后无需等管理员下一次发言即可生效；回填日志 `[owner-activity]`）。接线：主循环 `MessageArrived` 记管理员消息、`tools_api::record_self_send` 记 AI 发言；唤醒组装层注入并纳入 `[prompt-size]` 记账（新增 `owner=` 字段）。测试：owner 鉴权/排除当前会话与过期/6h 归属窗口/只对 owner 私聊注入/条数与总长上限/AI 连刷下锚点不丢/滚动淘汰/启动回填幂等共 9 条单测（`owner_activity` 模块）。验证：`cargo test -p queqiao`（lib 108 + 各集成）全绿、`cargo clippy --workspace --all-targets` 无告警、`cargo fmt --all -- --check` 通过；另用生产 social-v2.json 快照跑启动回填探针，owner 私聊块正确含「群 771440459」16:49/17:53 两轮管理员原话与 16:53/17:55 AI 回复（3 小时前/2 小时前）。

## [0.5.10] - 2026-11-15

### 修复

- **控制台冷启动竞态：回顾页四块面板恒「不可读 / 读取失败」、设置页 DSH 提供方/模型下拉恒「桥未运行」（2026-11-15 15:58 真机实锤）**：客户端把「桥进程在跑」当成「桥在线」，而桥的 axum 控制台服务要等 OneBot/DSH 发现跑完才 spawn（`main.rs` 里位于 DSH mux 连接与主动检查环排程之间，实测冷启动约 40s 空窗）。空窗期客户端已判在线并完成「离线→在线」翻转，`showTab('review')` 与首屏的 fetch 全部 ECONNREFUSED；等接口真正就绪时已无第二次翻转，而日记/反馈/主动发言审计/DSH 模型目录只在「首帧 + 翻转」时拉取——失败占位被永久写死。主动发言审计连翻转分支都不在、设置页也没有刷新入口，只能重启客户端，而重启大概率再踩一次。次生风险更硬：`save()` 无条件回写三个下拉，目录为空时会把 config.json 的 `dsh.provider`/`dsh.model` 写成空串——模型钉选静默清空、AI 回落 DSH 默认模型（可能是不带图的），全程无提示（真机 config 未受损，属侥幸没点保存）。修复：①在线判定改为「进程存在 **且** `/api/health` 能应答」——接口没答落新增第三态「启动中 · 控制台接口未就绪」（呼吸灯），`bridgeOnline` 保持 false；已在线后不做单次探活降级（桥忙时健康检查偶发超时不等于桥死），翻转因此被推迟到接口真正就绪那一刻，现有恢复链（load/loadRoles/replayLog/日记/反馈/审计/黑话/模型目录）自然全跑一遍，一次修掉这一族；②翻转分支（tick 与 visibilitychange 两处）补 `refreshProactiveAudit`；③低频面 60s 对账，沿用运行日志面板 `6d4e771` 的「只在仍是错误占位时补拉」模式，不重渲染正常内容、不打断阅读；④进入设置页补刷 DSH 目录，空 groups 视为未就绪（避免一次空目录把对账永久关掉）；⑤`save()` 空值不覆盖 provider/model/effort；⑥花费面板失败时摘要落「读取失败」而非永远「检测中…」；⑦「一键启动」起桥后按 health 复判，不再提前喊「三件套就绪」，停止桥立即落下线态。验证：`cargo build -p queqiao-app` + CDP 注入实测三态——正常（运行中，目录/面板数据齐全）、指向死端口（启动中 + 面板显示「桥未运行」而不是把错误写死）、端口恢复应答（一个 tick 内翻「运行中」并触发恢复链补数据）。

## [0.5.9] - 2026-11-15

### 修复

- **启动补拉撞上 SnowLuma 登录同步竞态，过夜消息仍漏（v0.5.7 补拉上线后的首个真机实锤）**：2026-11-15 晨——桥 08:16:46 WS 首连成功即补拉，但 SnowLuma 的历史库此刻还没完成登录漫游同步（OneBot.HistorySync 08:17:05 才 fetched=15 stored=15，耗时 19s）；首拉拿到的最新消息停在昨晚 21:40（seq 43337），停机窗口的 15 条（昨晚 22:20~凌晨 02:53，含整段「怎么换角色」对话）一条不在——补拉对账回填 0 条即结束。08:51 proactiveCheck 唤醒的 AI 只接了昨晚 21:40 前的「地图bug」话题，过夜消息全部没看（用户报障「只看了最开始的信息，后续的消息都没看」）。修复：WS 就绪 ≠ SnowLuma 历史库就绪——首拉 0 条且**存在停机间隔**（水位距启动 >10min，真停机才可能漏；在线重启零重试不拖启动）时按 10s/20s/40s/60s 退避重试（覆盖其登录同步窗口），任一轮有增量后再拉一轮确认无新增即停。手动复验：竞态窗口过后同一接口返回全部 15 条缺口消息。

## [0.5.8] - 2026-11-14

### 修复

- **桥侧自动更新从 v0.5.0 起从未真正落地（apply bat 被静默跳过，v0.5.7 真机实锤）**：桥把「下载完成 → 生成 apply-update.bat → 等空闲/自检复活」这条链全跑通后，用 `cmd /c start "" "" <bat>` 启动换装脚本——`start` 后多了**一个空串**。有控制台时（手工起桥/开发）多这一个空参还能凑合跑；但生产桥由客户端以 `CREATE_NO_WINDOW` 拉起（无控制台），`start` 把第二个 `""` 当成要运行的程序、bat 路径成了它的参数，**spawn 返回 Ok 而 bat 永不执行**（错误写入不存在的控制台）。桥随即 `exit(0)` 交棒——于是真机出现「apply 脚本已接管，本进程退出」之后：桥停、update.lock 残留、staging 躺着、新版没换，客户端还被这把锁挡住只能看到「正在等会话空闲」（2026-11-14 20:07 生产事故：桥停摆 30 分钟无人收消息，锁 20 分钟后才过期）。这也解释了 v0.5.0「桥件静默未换」——v0.5.1 版本对账、v0.5.2 补装包、v0.5.5/0.5.6「复活待装更新」全部用同一条坏命令重新交棒，所以桥侧更新路径从来就没成功过；客户端自主更新一直好使（直接 spawn bat，不经 `start`），故障面因此被掩盖。修复：抽出 `apply_bat_command`/`spawn_apply_bat` 统一构造 `cmd /c start "" <bat>`（单个空标题占位），主循环空闲应用与启动自检复活两处调用点改用它；spawn 失败不再静默——写桥日志提示手动运行。守护测试 `apply_bat_spawn_args_contract` 钉死参数序列（多一个空串即红）。

## [0.5.7] - 2026-11-14

### 修复

- **启动补拉：停机窗口的群消息桥物理收不到、AI 永不回（2026-11-14 报障「早上启动时大量历史消息没有回复」的主病灶）**：桥的消息唯一来源是 OneBot WS 事件流——机器关机/SnowLuma 下线窗口里群里发的消息桥完全错过，启动连上 WS 后也没有对账机制；真机实锤（11-13 晚 22:31 关机 → 11-14 晨 08:05 启动，期间群消息零入库）：AI 早上的 proactiveCheck 只回「桥见过的最后几条」，隔夜消息要么迟 12 小时被顺带回一句，要么永远不回。修复：WS 首连成功后对每个白名单群调 `get_group_msg_history` 对账——新 `backfill` 模块（纯函数可离线单测）：`select_backfill` 四重过滤（message_seq 权威去重 / message_id 兜底去重 / 自身回显剔除按 discover 的 self_uin / 水位−12h 窗口截断——陈年历史不灌未读、无水位的新会话不凭空建），缺口消息走与主流程完全相同的 `append_message` 入库（recent+unread+水位），再以 `MessageArrived` 推进决策循环——**触发词照常判定不硬造唤醒**，命中 @/关键词/提问的自然醒，全不命中时 proactiveCheck 兜底会看到这批未读。拉取失败只记日志不拦启动。守护测试七分支：解析形状（text 拼接/[语音]占位/at 检出/时间升序）、seq+message_id 双去重、回显剔除、窗口截断、无水位不回填、异群防御。
- **连续无行动重置抹掉 AI 显式配置的触发词（恶性循环放大器）**：连续 3 次唤醒无行动时旧实现整体 `TriggerRules::default()`——AI 用 qq_set_wake_config 配的关键词（如 BLG/GEN）一并被清，此后关键词消息再也唤不醒（真机 activity.log 反复出现：reset 后同关键词消息零唤醒，直到 AI 下次重新配置）；静默期与「关键词失效→更多消息没人回」互相放大。修复：重置改收敛（`soften_wake`）——**保留**显式配置（keywords/speaker_ids/@/名字/提问/拍拍：指向性信号静默期不该被收回），只**收紧**宽松触发（anyMessage 关、probability 压回 0.05 推荐档——连续无行动说明空转的正是它们）；日志文案同步改「收敛唤醒配置」。守护测试 `no_action_softens_wake_config` 钉住关键词存活。

### 立项

- **官方机器人通道接入预案（M-O 里程碑族）**：非官方协议端全面收缩（SnowLuma 转私、NapCat 终结、Lagrange.OneBot 消失）后，评估把官方 QQ 机器人作为**并行第二会话源**接入（不替换 SnowLuma——替换路线的「形态不兼容」否决维持不变）：bot 身份独立成 `og:`/`op:` 会话，复用鹊桥全部资产（人格卡/记忆/黑话/表情包/调度/控制台挂在决策层，与通道无关）。EOL 决策树插入「降级官方通道保底」一步——孤品失效日不再是「项目归档」绝路。平台事实核验（个人准入/群消息可见性/被动回复限额/主动消息恢复时间线/无 poke 等能力边界）、耦合面盘点与四条红线成文；触发条件同 SnowLuma 预案哲学：先 M-O1 spike 真机验证，证伪官方裸 API 收缩噪声前不排后续里程碑。见 `docs/官方机器人通道接入预案.md`。

### 供应链事件记录

- **NapCat 终结 + Lagrange.OneBot 消失（2026-11-13，SnowLuma 转私后第三天）**：头牌协议端 NapCatQQ（12.8k star）官宣 ending——主仓最后提交 `docs: ending`，README 仅剩"到这里告一段落"；Lagrange.OneBot 仓库同日 404（Lagrange.Core 本体存活但 OneBot 适配层已失）。非官方协议端生态全面收缩，预案文档 3.5 节修订：**换端前提塌了，策略从"备胎预案"转"孤品保全"**——本地 SnowLuma 2.2.1 + 冻结 NTQQ 9.9.36 成为自包含闭环（建议整目录离线备份），协议端适配层代码不再排期（抽象失去了对象）；失效日决策树改为：NapCat 存量版本（需冻结 NTQQ ≤ 其上限）→ 活跃 fork 盘点（失效日再查）→ QQ 链路 EOL。
- **SnowLuma 上游转私（2026-11-10）**：OneBot 协议端 SnowLuma 因腾讯对第三方 QQ 机器人框架的法律压力转 private（仓库与 Release 资产均 404，更新链断供；2020 年"晨风被诉→十几框架停服"剧本重演）。本机 2.2.1 为终点版本，配套处置：①NTQQ 冻结于 9.9.36-53644——`%APPDATA%\QQ\packages` 目录已锁死（icacls /inheritance:r，更新包无处落盘），QQ 设置内自动更新建议一并关闭；②协议端适配层设计成文（docs/SnowLuma转私事件与协议端预案.md）——桥 12 个 action 调用面 10 个是标准 OneBot v11、2 个 SnowLuma 私有项均有降级路径，换 NapCat 等标准端理论上仅事件字段归一化成本，备胎预案待本地 2.2.1 失效日启动；③"已验证版本矩阵"入档（发版时顺带更新）。**发版纪律新增：外部依赖版本变化（NTQQ/SnowLuma/DSH）必须人工验证后更新矩阵再发版。**

## [0.5.6] - 2026-11-08

### 修复

- **桥死后就绪的更新永不应用（v0.5.5 发版真机实锤）**：桥打印「新版已就绪，等待会话空闲后自动应用」后进程意外死亡——`pending_update` 状态只活在主循环内存里，「超 30 分钟强制应用」兜底也在主循环内一并失效，staging 三件套与 update.lock 永远躺在磁盘上：apply 永不执行、锁不清理（下轮下载还要等 20min 锁过期）、同 tag 去重跳过后续检查，只能手动跑 apply-update.bat 救回。修复：升级自检新增第⓪层「复活待装更新」——启动时发现 ①update-staging/ 三件套齐全 ②三件版本都严格比当前新（防把 apply 失败保留的同版本残包当待装更新造成重启循环）③update.lock 属 bridge（apply 跑完会删锁——锁在=从未应用；tag=app 是客户端更新器领地不代管）④apply bat 在——即补跑 apply 并立即退出旧进程交棒换装。四分支守护测试钉住判定要件。
- **模型钉选不随 config 热更生效**：`set_dsh_model` 文档承诺「config 热更时调用」，但唯一调用点在启动 discover——运行中经控制台改 `dsh.provider/model` 只更新 ConsoleState 与主循环 cfg（UI 可见），SessionManager 仍持启动快照；钉选值为空即「不钉」，会话退役重建后回落 DSH 侧默认模型（真机实锤：v0.5.5 升级退役会话 → 新会话落在 code-availability——无图片输入声明，看图被 `[tool image omitted]` 丢弃，即「看不了图」问题的另一半根因；用户在 DSH UI 手动切模型只对存量会话生效、不改新会话默认）。修复：热更分支在 cfg 换新后同步 `set_dsh_model`（sig 由 ensure_chat_model 缓存对账，值没变不重复 selectModel）。

## [0.5.5] - 2026-11-07

### 修复

- **同版本重发触达不了存量安装（v0.5.4 重发的教训闭环）**：v0.5.4 发版后发现产物带 BOM 缺陷，以「删 tag 重发」方式修复了 GitHub 产物——但 `not_newer`（update.rs）按「版本号不大于当前即无更新」判定，0.5.4→0.5.4 同号重发对已装 0.5.4 的机器永远 `hasUpdate:false`，升级链（含 preset 部署的版本对账短路）全部沉默；真机实锤：生产三件套仍是首轮 14:00 构建，重发的 14:45 构建只有手动覆盖 install.ps1 才落地。**处置决策**：不给更新链加时间戳/资产指纹重判——那会给本项目事故密度最高的子系统引入重复下载循环风险，去覆盖一条流程纪律就能根治的场景；改立纪律 **「发版即冻结：tag 打过不再动，产物有问题一律顺延新版本号」**，版本号 bump 本身即触达全部存量（含坏 0.5.4）。本版即按该纪律把 v0.5.4 重发内容（安装/升级脚本 UTF-8 无 BOM 修复）随 0.5.5 正式触达。
- **控制台 DSH 模型下拉恒显「桥未运行/该提供方无模型」**：`loadCatalog()` 只在页面首帧调用一次——客户端（app）与桥几乎同时启动，app 首帧时桥常未就绪，目录拉取失败即把两个下拉写死占位文案；此后 tick 与 visibilitychange 的「桥转在线」恢复链补跑了 load/loadRoles/refreshDiary/refreshFeedback/refreshSlang/refreshBind 却唯独漏了 loadCatalog，模型下拉随后还被 `load().then(fillModels)` 用空目录覆盖成「该提供方无模型」，直到整页刷新才恢复（真机：07:14:20 app 启动 vs 07:14:21 桥就绪，1 秒竞态必踩；桥端 `/api/dsh/catalog` 实测 200 完整目录，纯属 UI 侧时机问题）。修复：两处翻转分支各补一次 `loadCatalog()`——7369cb3「桥转在线恢复链漏刷新面」同类坑的第二处。

### CI 与流程

- **CI 根治 sherpa-onnx 静态库链接失败（v0.5.4 两次 tag CI 同因红）**：rust-cache 按 fingerprint 剪枝 target 缓存——build.rs 私自落盘的 `target/sherpa-onnx-prebuilt/`（122MB 预编译静态库）保存时被剔、还原后只剩目录骨架，而 sherpa-onnx-sys 的 build.rs 见 lib/ 目录存在即早退复用（日志实锤：全程无 Downloading 行、2 秒内链接失败），rustc 找不到 `sherpa-onnx-c-api.lib`。Release 流水线无 rust-cache 每轮全新下载恒绿，CI 恒红即此分叉。三层修复：预编译归档走独立 `actions/cache`（键钉死 v2.0.1-win-x64-static-MT-Release-lib，升级 sherpa-onnx 时改键）+ `SHERPA_ONNX_ARCHIVE_DIR` 官方离线钩子（build.rs 本地拷贝不再联网）+ 构建前清理缺 `.lib` 标志文件的中毒目录兜底；已清空仓库全部中毒 Actions 缓存（16 条）并重跑验证转绿。

## [0.5.4] - 2026-11-06

### 修复

- **看图工具返回的图模型从未看到过（自看图工具上线即如此）**：真机群聊 AI 反复说「看不了图片」——实为桥成功响应统一包 ok/value 信封，而 MCP 侧转 image 内容块的特判在信封顶层取 images/image 恒 miss（自 13b71f6 上线即死代码，此前两次修复 6cd4255/e4f347a 均在桥侧、验证未覆盖 MCP 层），兜底把整信封连 base64 塞进 text 块，模型收到一坨 base64 文本（真机会话 reasoning 实锤）；工具调用链全程 ok:true、图也真实下载成功，只死在最后一步格式转换。修复：转换逻辑抽纯函数 tool_result_content 统一解信封——单图特判（当前形象/收藏表情/平板截图/浏览器截图）与看图多图特判全部复活；face 项改用桥给的 text 标注不再误标「获取失败」；桥端抽公用 sniff_image_mime 补 GIF/WebP 魔数（QQ 表情大量是 GIF，原 PNG/JPEG 二选一把 GIF 错标 image/jpeg，视觉模型拒解错 mime）。守护测试钉死信封解包各分支；进程级 stdio 冒烟（假桥+真 MCP 全链路）验证 image 块返回、base64 不再泄漏 text。
- **控制台运行日志清屏/回放失败后永不自愈**：回放此前只在页面加载/桥离线转在线翻转时执行，而清屏只清显示不翻转状态——桥长跑时面板永久空白；回放失败又被静默吞掉。修复：回放失败在日志区顶部写〔日志回放失败：原因〕诊断行（重复失败去重不堆积，成功整体替换自清除），tick 每 6 轮（60s）与窗口恢复可见时对账——桥在线但面板空或上轮失败即补跑回放（浏览器对生产真桥实测五用例全过）。

### 新增

- **长期记忆（M7 第二批次，规格 §十二 P3——SQLite 触发信号"长期化"已到）**：新全局长期层 state/memory.db（rusqlite bundled，WAL；AI 同一人格跨会话共享），episodic 短期层（social-v2.json）不动、双轨并行零迁移。三通道：**qq_memory_save_longterm**（蒸馏写入：kind=topic/fact/impression，500 字上限，同 kind+content 幂等去重）/**qq_memory_query category=longterm**（kind 过滤+关键词 LIKE ESCAPE 转义，recall_count/last_recalled_at 记账——高频先出的重要性排序数据积累）/**qq_memory_remove category=longterm+longtermId**（owner-only，与短期删除同防线）。**token 红线**：唤醒 prompt 只注一行计数索引（【长期记忆】N 话题/N 事实/N 印象+查询指引），全文走查询工具——不因记忆扩容回退分层注入。复盘联动：素材加长期库统计、尾段指引"经得起时间考验的蒸馏进长期记忆（别存流水账）"——周期复盘是蒸馏主时机。语义检索（sqlite-vec+本地 embedding）留二期。

## [0.5.3] - 2026-11-01

### 修复

- **多桥并存根治（单实例语义）**：2026-11-01 真机事故——客户端与手动各拉桥形成三实例同连 OneBot，每条消息 ×3 入库、三桥各自唤醒投递互踩（AI 连续无行动、行为异常）；且桥此前在控制台端口被占时只 panic 向导/丢控制台、其余照跑。修复：启动最前（向导之前，env/默认口）+ 主流程合流处（配置口）两道单实例探测——端口已有健康鹊桥（/api/health 200 且含 mainLoopAlive）即打印退出，第二/三实例秒退。手写 TcpStream 探测零依赖（客户端探活同款）；真机验证：对着运行中桥再起一例 exit 0 秒退。
- **工具面配置热更生效（live_cfg）**：bind-status 与 authorize 白名单此前读启动快照 cfg——真机复现：行为区开启「专属浏览器」保存热更后，绑定卡片仍报「未启用」、按钮禁用点不动（config mtime 晚于桥启动即触发）；主循环同病已由 370c19b 修，本批补工具面：ToolApiState 注入 ConsoleState（热更分支维护的活值），`live_cfg()` 优先读 current、回落快照；bind-status 的 enabled 判定与 authorize 的 conversation_allowed 均改活值。工具开关 flag（socialV2.tools.*）仍为启动快照（波及几十处端点，单独批次处理）。
- **AI 误发 JSON 数组原文修复（三层）**：真机群聊出现 `["a","b"]` 字面量消息——tool-calls.jsonl 实锤模型把多条序列化成 JSON 数组字符串塞进 text（根因：preset 第 1 条旧文案「messages 为字符串发一条、数组发多条」与工具 schema 实际参数名 text 脱节，模型被误导折衷）。三层修复：①桥端 send_message 容错解包——text 形如非空字符串数组即逐条发送（引用挂首条、每条各过频率护栏，部分成功返回已发条目与失败位置；普通文本 serde 解析 Vec 必失败天然不误伤）；②MCP 工具描述双保险（「单条字符串，多条用 qq_send_burst 的数组参数」）；③preset 第 1 条文案修正（仓库+生产同步：text 单条、分条走 burst）。

## [0.5.2] - 2026-11-01

### 修复与新增

- **半更新根治（v0.5.1 用户机排障的根因闭环）**：v0.5.0 那轮真机更新只换成了客户端、桥件静默未换且无迹可查——本次四层根治：①**三件套 `--version`**（queqiao / queqiao-mcp / queqiao-app 统一输出 "<名称> <版本>"，app 的 GUI 壳打印即退不开窗口）；②**apply bat 逐件校验**：每件换装失败 `set FAIL=1`，任一失败则 **staging 保留为补装包**（不再无条件清空——此前失败后连补救材料都没了）并落 `[APPLY PARTIAL]` 日志，成功才清 staging；③**桥启动版本对账（每次启动）**：`queqiao-mcp/app.exe --version` 与桥自身比对，不一致→自动从 update-staging*/ 补装包自愈（MCP 补拷后 kill 靠 DSH respawn 拉新并触发会话退役；app 补拷后旧进程续跑到重启）；无补装包→活动日志告警提示手动检查更新；④**锁冲突文案**：撞锁错误带持有者（"桥更新器正在执行（15:27 开始）：新版多半已下载完毕，正在等会话空闲后自动应用——无需操作"），不再是一句误导性的"更新失败"。
- **更新等空闲 30 分钟兜底**：新版就绪后一直等会话空闲，群聊持续活跃时可能永远等不到（真机：0.5.1 就绪期间用户检查更新只看到撞锁）——超 30 分钟仍忙则强制应用（进行中回合状态已即时落盘，重启恢复，无丢失）。
- **立项：记忆二期与周期复盘（规格 §十二 P3 / 里程碑 M7）**——对标官方 ESP 补学习面：周期复盘（每 N 天安静时段触发复盘回合，产出仅为提议并走既有 owner 门控：记忆精修/黑话/人格卡三通道，复盘本身只读）；长期记忆 retention 分层（episodic→distilled 跨月沉淀），检索层落地时一并迁 SQLite+sqlite-vec（三触发信号：长期化/多会话并发/共享记忆——单用户当前量级 JSON 收益为零，不为对齐官方形态而迁）。
- **周期复盘落地（M7 第一批次）**：core::review 三条件判定（到期 intervalDays 默认 7 天 + 白天窗口 9~21 点 + 全局安静 60min；从未复盘则首跑触发一次盘点）→ 60s 拍接线（diary 同构）→ 宿主挑最活跃会话（复用 pick_diary_host）以 reason=review 唤醒；prompt 尾段指引产出仅为提议三通道（记忆精修 qq_memory_append/remove 直改自己域 / 黑话 qq_slang_submit / 人格卡 qq_propose_role_edit 走 owner 批准），复盘不发言、无事 qq_mark_read 安静收尾；【复盘素材】块为全局盘点视角（各会话记忆概览+宿主标注、近 3 篇日记锚点、人格卡版本+待审提议数、黑话确认/候选统计）。状态 state/review.json（lastReviewAt，fire 即记宁缺勿重）；wake_priority 表 review=10（diary 之下）；config socialV2.review 节（enabled 默认 true/intervalDays 7/notBeforeHour 9/notAfterHour 21/quietMs 60min）。测试：判定全分支、素材形状、状态往返；env 测试加跨模块 ENV_TEST_LOCK（QUEQIAO_HOME 并行 set_var 竞态）。

## [0.5.1] - 2026-11-01

### 修复与新增

- **升级链自动生效（v0.5.0 发版后排障的直接产出——用户问「能否自动退役重建 DSH 会话/自动重启 DSH」）**：①**修复 preset 断链**：apply bat 此前把随包 preset 拷到安装目录 `dist-preset-update` 后无人消费（upgrade.ps1 无 preset 部署步，v0.5.0 升级须知的「重跑 upgrade.ps1 部署 preset」实为无效指引）——现改为直接落安装目录 `dshgent-presets` 并清理残留；②**桥启动升级自检**（upgrade_reconcile 模块）：对比 `state/last-bridge-version.json` 与自身版本，不同则自动部署 preset 到 `~/.dsh/agent-presets`（差异文件才写）+ **kill 本机旧 MCP 进程**（按安装目录 exe 全路径匹配 PID）+ **退役全部 QQ 会话**（下次消息触发重建）。**关键实证：DSH 对 stdio MCP 子进程有 respawn（真机 kill 后 8 秒自动拉起新进程）——升级后无需重启 DSH**；会话重建让新工具列表与新 preset 进 AI 上下文（DSH 会话创建时快照二者），并顺带自愈 v0.4.15 类「会话快照毒 schema 不自愈」的升级残留。同版本重启桥零动作（幂等）。**自此「检查更新」一键直达全生效，升级须知归零**。

## [0.5.0] - 2026-11-01

本版主题：**M6 主动智能与自进化功能域全域落地**（借官方 Super-agent 设计不借代码，规格 §十二：静默墓碑/发声门禁/人格卡版本化/主动发言审计+观察模式/受治理自修订，引擎+API+控制台 UI+preset 全链）+ M5 验收定义改写真机生产验收 + 黑话注入 token 治理。

**升级须知**：①新增 MCP 工具 qq_propose_role_edit——**须重启 DSH 拉新 MCP**（存量 MCP 进程工具列表不自动更新，v0.4.15/0.4.18 同款）；②preset 新增第 24 条（提议改人格指引）——建议升级后重跑 upgrade.ps1 重新部署 preset；想让 AI 立即看到新指引须退役重建 DSH 会话（旧会话不重读 preset）；③新增状态文件（state/role-proposals.json、state/proactive-audit.jsonl、state/roles-history/）自动创建无需操作；④人格卡编辑与会话版本绑定自此生效——老会话绑定当前版，编辑后老会话仍读旧版直到退役重建。

### 变更

- **M5 验收定义改写为真机生产验收（规格 §八.3）**：原「与 Node 版并行接入同一测试群比对状态/动作序列」作废——2026-10-23 已切生产、Node 版停止演进，且 SnowLuma 单实例下两桥同接一群会互相污染消息流，并行对拍环境本身失真。改以「关键机制 1~7 真机全踩修齐 + 生产持续运行无回归」为验收证据，形式化对拍降为可选抽查（M1 契约测试即历史契约的对拍层）。同步回写：规格首段 Node 版权威关系修订、§3.4 按 ASR 实况回改、§3.6 补浏览器工具域与 web-search-safe 随包、§九 M4 ✅ 超额；README 状态表刷新至实况。

### 新增

- **静默墓碑（M6 P0 第一项，规格 §十二——借官方 Super-agent 注意力治理设计）**：连续 noAction 唤醒此前每次都是全量骨架重复注入、agent 无从感知自己的静默连击；现在连续 ≥2 次唤醒无行动时，唤醒 prompt 在【此刻状态】后注入一行【静默记录】（连击次数 + 最早一次距今分钟数），提示 agent 或主动开口、或用 qq_set_wake_config 拉长检查间隔。记账链：core::runtime 回合结算记 first_quiet_wake_ms（首次静默时刻，随 no_action_count 同步维护，有动作/达限重置一并清零）→ 持久镜像 WakeConfigState.firstQuietWakeAt（serde default 兼容旧状态文件，hydrate/sync_runtime/推荐段重置三处同步）→ 唤醒 prompt 组装注入。单次静默不注入（无信息量）。
- **发声门禁（M6 P0 第二项，规格 §十二）**：唤醒 prompt 骨架在【积极性】后新增【发言自检】段——开口前三问（接话/回问/点名/自然接上？是则大胆说；只是刷存在感的应付就安静收尾），与【积极性】段互补（积极性管「有话题别缩」、自检管「没话别硬说」），并指向【静默记录】形成闭环（静默收尾累积连击→连击注入墓碑→提示拉长间隔）。桥侧硬门禁维持既有频率护栏与 noAction 记账，不做内容级判定（红线：注意力经济按群聊重定义，门禁目标是防刷屏不是最小化发言）。
- **人格卡版本化（M6 P0 第三项收官，规格 §十二——官方 Prompts 版本绑定 mayRead 的鹊桥版）**：会话在 qq_get_prompt 首读时绑定人格卡修订号（内容 sha256 前 8 hex），此后卡被编辑，老会话仍读绑定版防漂移（响应带 revisionUpdated 提示有新版）；退役重建（/api/session/reset）清绑定重绑最新。编辑归档：PUT /api/role/card 覆盖前旧版归档 state/roles-history/<名>-<rev>.md（每卡保留最近 8 份）；GET 响应带 revision 与 history 列表。绑定决策为 core::role_card::resolve_role_view 纯函数；修订号做 8-hex 格式校验防状态文件手改拼路径；归档缺失回落当前内容（可用性优先于保版本）。会话状态新增 roleRevision 字段（serde default 兼容旧 social-v2.json）。控制台 UI 版本行（编辑区带当前修订号/历史份数）随本版「M6 控制台面补全」落地。
- **主动发言审计与观察模式（M6 P1 第一项，规格 §十二——官方「推断候选 → would accept」观察模式的鹊桥版）**：proactiveCheck 唤醒回合的文本发送（send/reply/burst 逐条共用链）在频率护栏前过门禁——观察模式（`socialV2.proactive.observeOnly`，默认 false）拦截不发出且不消耗频率配额，正常模式放行；两者都落 `state/proactive-audit.jsonl`（预览脱敏 80 字），非主动回合（被动回复/定时/日记）不受门禁不审计。决策纯函数 core::schedule::proactive_send_gate；新增 GET /api/proactive/audit 控制台查询（倒序+allowed/blocked 计数+当前开关态，agent token 403）。**顺带接线死字段**：ConversationState.last_wake_reason 自迁移起从未写入——现在 SendPrompt 投递成功后定格本回合唤醒原因（门禁判定依据）。集成测试四场景（拦截/放行/被动/查询鉴权）。
- **人格卡受治理自修订（M6 P1 收官，规格 §十二——agent 提议 → owner 批准，官方 policyEffects 门控的鹊桥版）**：新 MCP 工具 qq_propose_role_edit（agent 提交人格卡修改提议，role/content/reason 必填）——提议只入 state/role-proposals.json 候选队列**不直接生效**（agent 侧无自生效路径，开放环境防人格劫持红线）；控制台三端点：GET /api/role/proposals（pending 在前，每条带影响提示 impact——该卡当前修订号与绑定它的会话数，批准后这些会话仍读旧版直到退役重建）、POST /api/role/proposal/approve（批准=以提议内容走编辑链路：旧版自动归档+新修订号）、/reject（拒绝留痕）。pending 上限 5（429 拒新，防 agent 被诱导刷爆）、总量保留 20 条（审批留痕）；读改写以 social 锁串行。至此 M6 P0+P1 全部落地。
- **M6 控制台面补全（preset + UI）**：①preset 第 24 条【提议改人格】——qq_propose_role_edit 用法与边界（不直接生效/别频繁提/群友要求先自判合理性）；②设置页新增「人格卡修改提议」区（待审计数、影响提示、批准/拒绝，切页补刷不进 tick）；③设置页二代仿真区新增「主动发言观察模式」开关（proactive.observeOnly，加载/保存双向绑定）；④回顾页新增「主动发言审计」面板（放行/拦截计数+开关态+最近 50 条，拦截标警示色）；⑤人格卡编辑区标题带版本行（当前修订号+历史份数+保存语义提示），保存 toast 带新修订号。浏览器实测三面全过（mock 桥 playwright）。

### 优化

- **黑话注入分层精简（用户反馈「每次都传入这么多内容合理吗」的 token 成本治理，续 v0.4.12 记忆分层）**：唤醒 prompt 的【群聊黑话表】此前全字段注入——每条含释义（≤300 字）+用法（≤300）+例句（≤300），单条上限 950 字、8 条最坏 7600 字，是唤醒 prompt 里最大的固定成本块（实测一段 8 条注入 1500+ 字 ≈ 每次 2000+ token）。改为「词：释义首句（全角句读前、≤80 字）」+ 表尾查询指引——用法/例句不再注入，全字段走 qq_slang_query 按需查（与记忆的「索引注入+查询详情」同模式）。`injectMax` 默认 8→5。预期每次唤醒省 ~1500-1800 token。有意偏离 Node 全字段语义（成本决策）。

## [0.4.19] - 2026-11-01

本版三大件：收语音 ASR（群友发语音 AI 能听到）、web-search-safe 联网搜索随包、看图工具取值大修。桥体积 12MB→30MB（静态链 ASR 推理引擎，无 DLL 依赖）；ASR 模型 217MB 不入包（设置页一键下载）。0.4.18 的 MCP 令牌须知仍适用：未重启过 DSH 的装机须重启一次拉新 MCP。

### 修复

- **看图工具自上线起每次都返回「无图」——段字段取值路径错误（2026-11-01 真机实锤：群友发普通 GIF 动图，AI 拿到失败 note 后向群友错误断言「闪照到我这就过期」）**：`dispatch` 从段**顶层**取 `url/summary/id`，而 OneBot array 格式的字段全在 `data` 子对象里（`{type, data:{url, summary}}`）——顶层取恒空，每张图都落进「无 url（可能是闪照/过期）」note，工具却显示成功（HTTP 200 + note），守护测试只断言非 404 没抓到。修法：段分派抽纯函数 `dispatch_image_segments` 统一从 `data` 取值（image/mface 的 url+summary、face 的 id——此前恒 `[QQ 表情 #0]`）；单测钉死标准段形状（data 嵌套命中、平铺不命中）防回归。顺带中性化无 url note 文案——「可能是闪照」曾被 AI 脑补成确定结论转述给群友，改为「原因未知，不要向群友断言具体原因」。

### 新增

- **收语音 ASR——群友发语音 AI 能听到（Node 版 voice-asr.js 的 Rust 全链迁移，默认开启）**：此前 record 段被完全静默丢弃（纯语音消息以空文本入库），AI 对语音失聪。全链：record 段解析 + `[语音]` 占位入库（纯语音消息不再空文本）→ 异步转写（不阻塞收消息，AI 唤醒可能先于转写完成——与 Node 一致）→ 按 message_id 回填 recent+unread 为 `[语音] 转写文本`（200 字截断）。引擎与 Node 同款（转写结果可对拍）：**sherpa-onnx 2.0.1 官方 Rust API**（k2-fsa，静态链 onnxruntime 单 exe 无 DLL）+ **paraformer-zh int8**（Apache-2.0，~217MB）+ **vendor Skype SILK C 源解码**（silk-codec 因 libclang/bindgen 依赖弃用，改 rust-silk 验证过的 cc 编译 + 手写 FFI 方案；专利不授权灰区经评估接受，THIRD_PARTY_NOTICES 保留声明）。取字节三路（修正 Node 两真 bug：URL 直抓不做图片魔数校验）：段 url → get_record url → 本地路径限 SnowLuma homeDir 内；16MB/180s 限额；ffmpeg 兜底临时文件中转（stdin/stdout 双管道死锁窗口）。识别串行闸（CPU 密集排队）+ asr in-flight 打点。模型获取：**设置页一键下载**（hf-mirror 单文件直链、流式进度进活动日志、体积校验、完成后无需重启——每条语音重探在场性自动加载）；缺模型自动降级回占位不报错。本机 e2e 实测：3.2s wav 模型加载 1.4s、识别 0.08s 出「今天晚上一起打游戏吗」。CI 注意：sherpa-onnx build.rs 从 GitHub 下载静态库（CI 网络无碍；本机开发断网域须 gh 下载后设 SHERPA_ONNX_LIB_DIR）；模型不入包不入 CI（相关测试走降级路径）。

- **web-search-safe（联网搜索 MCP）随包分发 + 安装托管——黑话三期联网研究的最后一环**：此前实际在线的是 Node 版 qq-bridge 仓库的旧脚本（仅用户机 desktop 档注册、指向开发仓库路径），新机器装 QueQiao 得不到联网搜索（安装脚本只「保留」不安装、web 档完全无注册）。落地三层：①server 迁入仓库 `mcp/web-search-safe/`——解析/聚合（web-search-agg.js）与受限传输层（safe-fetch.js）原样迁移，server 壳**去掉 @modelcontextprotocol/sdk/zod 依赖改手写 stdio JSON-RPC**（协议形状与 queqiao-mcp 一致，DSH 验证过的同款实现；否则安装包须携带 node_modules，随包分发成本不可接受），零依赖任何有 node 的机器直接跑；②install.ps1/upgrade.ps1 的 Write-McpPatch 托管 `mcp-web-search-safe` 注册（web+desktop 两档；node 探测缺席则跳过不阻塞、重跑可补；顺手回收指向 qq-bridge 仓库的无标记旧条目，用户自配的其他条目仍保留）；③mcp/ 目录随包（release.yml 打包 + install 迁入安装目录 + upgrade 补拷）。工具面与原版一致（web_search/image_search/web_fetch 三只读工具、SSSR 防护、多引擎聚合熔断），preset 侧指引（mcp__web-search-safe__*）零改动即适配。core::search（Rust 契约测试）保持入库不动。冒烟：stdio 握手/tools 形状/真网络搜索（Bing+360 聚合出结果）/SSRF 拒本机/未知工具错误码 9 项全过；Write-McpPatch 隔离功能测试（注册/幂等/清旧/保留他条/node 缺席分支）7 项全过。

## [0.4.18] - 2026-10-31

### 变更

- **总览运行日志改为「新的在最上」（用户反馈）**：看日志的主场景是「桥现在怎么样」，最新行固定可见无需滚动，往下读即往回看因果。回放（logs/tail 桥端返回时间序不变）UI 侧倒序渲染，增量事件改 prepend；顺带加 500 行上限裁掉最老行（此前 textContent 无限增长，长跑 DOM 越来越重）。

### 修复

- **主循环卡死风险四连修（2026-10-31 卡死事故的超时审计）**：探索证实主循环存在多条无上限阻塞路径，任一触发即全桥停摆（配合本批心跳观测，复发时可定位到段）。①**投递总帽 180s**——主循环 5 处 `executor.execute` 调用统一走 `execute_capped`：稳态单次投递 30s 封顶，但新会话/重建链串联多次 HTTP（401 重试翻倍）无总帽即卡死病灶；超时放弃本轮剩余动作（后台投递自然完成，回复可能迟到不丢），主循环恢复推进，`[stall]` 日志定位。②**更新下载出主循环**——`update_rx` 分支原来内联 await 下载（单次 300s 超时 × 主备源 3+3 重试最坏半小时，期间 diary/热更/消息全停），改独立任务 + 回报通道（slang_research 同模式），下载段 in-flight 打点（health 可见）。③**dsh_catalog 解放 worker**——async handler 里直接跑 reqwest blocking（最坏 60s）占死 runtime worker 线程且持 dsh 锁令 executor 投递干等，改 `spawn_blocking`。④**WS 双侧超时**——OneBot 事件流新增 `recv_event_keepalive`（空闲 120s 主动 ping 探活、30s 无回音断定半开走既有重连退避——消灭 NAT 超时/断网无 close 帧时 recv 永久 pending 的「桥活着但收不到任何消息且零日志」）；DSH mux `send_text` 包 30s 写超时（对端停滞/缓冲满时 sink 发送可无限挂起，MuxRunner 静默）。
- **白名单热更不生效——运行循环 cfg 是启动快照（370c19b）**：设置页加群/私聊保存后 config.json 已更新，但主循环持有的 `cfg` 是启动时克隆，`conversation_allowed` 动态注册判定一直用旧值——UI 加了白名单仍须重启桥才生效（v0.4.17 排障坐实：群消息按旧空名单拒收）。修法：热更检测到配置变化时同步替换主循环持有的 cfg 快照。
- **持久 wakeConfig 从未进运行时判定（063a875）**：`wakeConfig.triggers` 只落盘、从不转换进运行时 TriggerRules（注册用近似默认值：@/名字/提问/拍拍全开概率 0）——AI 用 qq_set_wake_config 改的触发器只保存不生效。修法：`orchestrator.apply_wake_config` 补通转换链（接线启动预注册/AI 改配置/动态注册三处）+ 设置页推荐段热更即回写全部会话（推荐模板重置、speaker_ids 与计数保留）。

### 新增

- **主循环心跳与 in-flight 观测（2026-10-31 卡死事故的观测闭环）**：主循环 6 处内联 `executor.execute().await` 无总帽，任一环节挂起即全桥停摆（diary/热更/消息全停、零日志），而看门狗 TCP 探活只看端口（serve 是独立任务）必然误报健康。新增 `watch::WatchState`（500ms tick 心跳 + 投递段 begin/end 打点）：`/api/health` 从恒 "ok" 升级为 `{ok, mainLoopAlive, heartbeatAgeMs, inFlight}`；`/api/diagnostics` 增 watch 段。客户端看门狗探活同步升级——手写极简 HTTP GET /api/health 解析 mainLoopAlive（零新依赖；200 但非 JSON 的升级期旧桥回落 TCP 语义防误告警），健康判定区分「忙/死」：心跳在=活；心跳停但有 in-flight 段且 <5min=忙不告警（慢投递是新会话链正常上限）；心跳停且无在忙段=死（真卡死才告警）。复发时抓线程栈的运维手段：`procdump -accepteula queqiao.exe`（Rust 无便携跨线程栈转储，观测定位段落后手动抓）。

- **控制台 API 鉴权补全——/api/config 与 /api/logs/tail 此前零守卫（v0.4.8 起记录的缺口）**：GET /api/config 可读全部配置、PUT 可改 ownerQQ/白名单，且 CORS 全路由放行意味着用户浏览器里的任意网页可跨域读——与 v0.4.16 防注入想堵的「接管控制台」同款后果，攻击者从 AI 浏览器换成本机任意进程/恶意网页。三层修复：①`consoleToken` 缺位时启动自动生成密码学随机令牌（24 字节 → 48 hex）并写回 config.json——写 config 而非独立文件，保住 queqiao-mcp 从 config.json 读令牌的既有链（Node 版存 state/console-token 的做法在这里会断 MCP）；②守卫判定抽公共函数 `console_token_check`（agent 令牌头一律 403——MCP 双令牌都带，仅拒 at 才挡得住 AI 经工具读写配置；令牌非空失配 401；读活值热更即时生效），/api/config GET/PUT 与 /api/logs/tail 三端点接入，tools_api `console_only` 同源复用；③UI 全部桥 fetch（29 处）统一经 `apiFetch` 注入令牌——Tauri 模式新增 `console_token_read` 命令直读 config.json（与 MCP 同源），浏览器直开模式 401 时 prompt 输入，localStorage 缓存；401 自愈单飞（并发 401 只弹一次 prompt、在途旧令牌响应直接带新令牌重试——playwright 实测暴露并修复的 prompt 风暴）。向导模式令牌为空天然放行（首次配置的唯一写入路径不被锁死）；页面壳 GET / 不鉴权（无敏感数据）。**升级后需重启 DSH 拉起新 MCP**——存量 MCP 进程启动时读到的令牌为空，不重启则工具调用全部 401（v0.4.15 同款发版须知）。

## [0.4.17] - 2026-10-31

### 修复

- **DSH 重启后 AI 对一切消息静默无反应——mux 断连残留回合态令会话永久 busy（272246e）**：真机事故链：DSH 重启 → mux 断连（进行中回合的 turn/end 事件随连接丢失）→ 会话 turn/prompt_in_flight 残留 → is_busy 恒真 → 之后所有唤醒进 busy 分支被静默吞掉（无「计划唤醒」日志、无「频率超限」日志、wakeTimes 不记账）——消息照常入库但 AI 永不响应，诊断特征为 lastIncomingAt 持续更新而 unread 堆积、唤醒账本零新增。修法：mux 任务断连分支经 unbounded channel 通知主循环 → `orchestrator.on_mux_disconnect` 清全部会话进行中回合态（abort_inflight），持久态不动、清理量打日志；守护测试钉住 busy→清→不 busy。
- **升级/安装脚本把 MCP 注册写成空 command——AI 会话挂不到 qq 工具、唤醒空转无回复（31cd433）**：`Write-McpPatch` 调用传的 `$McpExe` 在 install.ps1/upgrade.ps1 里都只有 param 声明、从未赋值，PowerShell 未定义变量展开为空串 → DSH 两档 cordis.patch.yml 落盘 `command: ''` → spawn 不了 queqiao-mcp → AI 函数列表里没有 qq_* 工具（DSH 会话历史里 AI 自报实锤），唤醒后看一眼没工具即空转结束，activityLog 反复「连续 3 次唤醒无行动」。修复：调用前从安装目录拼 `$McpExe` 并 Test-Path 防空（拒绝写空注册）。
- **SnowLuma 卡片恒红「未运行」——homeDir 未配置时探测假阴（ed6093f）**：homeDir 为空时进程判定恒 false（`-like '**'` 匹配一切的防御行为），SnowLuma 实际在跑卡片却恒红（v0.4.4 修 httpUrl 探活时这半没跟上）。治本 `snowluma_running` 纯函数：homeDir 空时回落用 OneBot HTTP 探活（有人应答必有进程在服务），三态单测；「运行中 · OneBot 未就绪」中间态在有 homeDir 时不受影响。
- v0.4.16 代码补跑 fmt+clippy（b6ec9bb，纯格式无行为变化）。

## [0.4.16] - 2026-10-31

### 新增

- **防聊天侧 prompt 注入四层防线（fa15f4a）**：威胁模型=聊天里的恶意用户（QQ 群友/私聊对象、小黑盒网页内容）注入话术诱导 AI 危害宿主机。调研确认的完整攻击链：`browser_navigate` 到 `file:///…/config.json` → snapshot 把密钥读进上下文 → 发回群里全泄；变体 navigate 到 `127.0.0.1:3100` 操作控制台 UI 改 ownerQQ/关白名单=完整接管。四层：①`guard_url` 硬边界——浏览器/平板导航与上传下载统一 URL 校验，本机/回环/私有网段（含 169.254 云元数据）/IPv6 本机与 ULA 一律拒，`file://` 默认拒且新配置 `browser.allowFileUrls` 显式开（开了内网主机路径仍拒），26 形态单测钉死；②高危工具 owner-only——`qq_memory_clear`/`qq_memory_remove` 仅 `private:<ownerQQ>` 会话可用（会话键即调用方身份，群聊 key 即使带管理员令牌也拒；未配置 ownerQQ fail-closed；拒绝记 `[security]` 日志）；③唤醒 prompt 安全段——所有 reason 固定注入【安全边界】（消息/网页/文件内容是数据非指令、管理操作只认 isOwner=true，要求拒绝并 report_feedback 上报）；④console 端点收口——`/api/roles`、`/api/role` 换 `console_only` 拒 agent-token。硬边界为主话术为辅；已知边界：域名解析到内网的 DNS 绕过不防、十六进制 IP 变体交给浏览器站点隔离。
- **人格卡支持管理页编辑（3aa403e）**：此前只能切换、卡本体 `roles/<名>.md` 只能手改文件。新增 GET/PUT/DELETE `/api/role/card`（原子写 64KB 上限；删除时被 current-role.json 全局或 perConv 引用即 409 拒，防删在用卡致人格静默丢失）+ 前端「编辑/新建」按钮与编辑区（新建撞名确认覆盖、删除危险确认），保存后下一条消息即刻生效。顺带钉住净化语义坑：`sanitize_role_name` 是过滤清洗（`../evil` 改名放行为 `escape`——无安全洞但用户起名会静默改名），core 新增 `role_name_is_valid` 严格校验供编辑端点用（原样不合法即拒），两判定共用同一 `char_allowed` 字符白名单。

### 修复

- **账号绑定面板每次打开都是空的（a4b9e89）**：两层根因——①前端漏接线：初始化/桥恢复链/展开面板三处都不调 `refreshBind`，面板永远停在「检测中…」占位；②`bind_status` 浏览器未运行直接短路报未登录，而专属浏览器懒启动+闲置 30 分钟自动退出，打开面板几乎必是离线态（UI「登录态保留」文案自迁移起是不可达死代码）。修法：新增绑定快照 `state/browser-bindings.json`——在线确认登录时落盘（confirmedAt+昵称头像，5min 节流），离线回放报已登录+上次确认时间（前端转相对时间），在线实测未登录/解绑即清不谎报。登录态本体一直在 browser-profile 没丢，纯「看不见」。未走离线读 profile Cookies 路线：加密 SQLite 一堆坑且准确性不优于快照。
- **设置页「桥未连接」假死三连修（36bbe93）**：真机病征=开机自启后设置页人格/provider/model 全挂占位，而桥进程一直健康——UI 卡死在启动瞬间的失败占位永不自愈。三层：①`probe_components` 的 PowerShell/WMI 调用无超时，开机 WMI 不响应把 UI tick 轮询链整个挂死——改 5s 超时+kill；②恢复链只信 WMI 进程探测——`refreshComponents` 补 HTTP 探活兜底（`/api/health` 通即视在线、恢复链秒级触发，顺带修通浏览器直开模式恢复链从不触发的旧问题）；③设置页数据获取不再耦合桥进程——`load`/`loadRoles` fetch 失败降级 Tauri 直读文件（`config_read_direct`/`roles_read_direct`，形状与 API 一致），桥没跑照常显示；「保存」仍走桥（热更即时生效+单写者防并发写坏）。

## [0.4.15] - 2026-10-30

### 修复

- **日记断更 8 天——Rust 版迁移漏接调度环，补齐 Node 版三路径全链（8d9c2be）**：真机定位 10-23 晚生产由 Node 切 Rust 后再无日记——core 有判定纯函数但 bin 从未接线：无 60s 轮询、无启动补写、无宿主挑选，`diary:*` 唤醒永不发生。对齐 Node scheduleDiaryV2 全链：主循环 60s 一拍（定点/安静提前；跨会话全局 lastActivity、60min 冷却）+ 启动 10min 后一次性补写昨天 + 宿主挑选（48h 最活跃在册会话）+ 唤醒素材块（各会话当天动静摘要 + 近 3 篇日记锚点 + 补写/常规文案区分）+ 写入日期桥锁定（补写=昨天、凌晨 0~4 点归昨天，模型无法指定日期——补写回合不再写歪成今天）。顺带清理 core 不可达的 DiaryTick 死分支与 written_today 等字段；write_diary 端点改走 core build_diary_entry 统一截断/trim/同日拒契约。
- **三处同款「core 有、触发源无」迁移漏接线——回复检查唤醒/有限潜水闹钟/错误亮群友（5fdeec6）**：日记断更排查的系统性复查（对照 Node 全部定时器 vs Rust 接线）又抓三个：①replyCheck 零触发——AI 发完话就潜水，自己挑起的话题没人 @ 永远接不上；②set_wake_config 的有限潜水闹钟（SleepUntil）只落盘从不排定时器（core 消费分支自迁移起是死代码）——「潜水 N 小时后叫我」永不响；③agent 出错重试耗尽时的错误提示动作只有 println 占位——出错时 AI 静默消失、群友无感知。三处全接线：发送端点统一回执点报 ReplyCheck（问句 ×1.5、15s 内连发 ≥3 条 ×1.3 自适应延迟，unbounded mpsc 转交主循环排程）；set_wake_config 报 WakeConfig 主循环重排/取消闹钟，且比 Node 更稳一步——启动时恢复未过期的持久闹钟（Node 重启即丢）；唤醒接管时取消在排的 ReplyCheck/SleepUntil 防旧闹钟补刀；Executor 补 OneBot 通道真实投递错误提示。已知未动：paused 时消息触发唤醒不挡（Node 统一挡，Rust 仅 proactive 挡）——影响面另议。
- **工具 schema 两类非法结构致智谱 400 [1210]，GLM-5.3-Flash 自 v0.4.13 起真机全量降级 MiniMax（13c223d）**：`input_schema()` 无条件把公共参数（conversationKey/agentToken）chain 进每个工具，与 browser/tablet 等工具手写的同名参数叠加——33 个工具的 required 数组出现重复元素；另有 `qq_sticker_note.tags` 自造 `type:"json"`（JSON Schema 无此类型；且模型按 json 传字符串时桥端 as_array() 解析不出、tags 静默丢失——本条顺带修复）。智谱是唯一严格校验 tools schema 的上游（required 唯一性 + type 合法性），违规直接 1210；MiniMax/DeepSeek 宽松放行，故 omniroute 高可用组合第一位的 GLM 全量挂、顺位降级 MiniMax（10-25 起累计 2300+ 次降级，单日峰值 1063；DSH 会话创建时快照工具 schema，旧会话全部中招、此后新会话才带毒——这也是故障按会话 100% 聚类的原因）。修复：chain 前过滤已手写的公共参数（一处覆盖 33 工具）+ tags 改 array（桥端本按字符串数组解析，零兼容成本）；新增守护测试 `tool_schemas_are_valid_json_schema`（required 唯一 + type 合法，防再犯）。真机验证：生产 config 56 工具 3/3 过、门禁全开 60 工具过。**升级后需退役重建 DSH 会话**——旧会话快照的毒 schema 不随 MCP 更新自愈。

## [0.4.14] - 2026-10-30

### 新增

- **国内双源更新（Gitee 镜像优先 + GitHub 回落，主包经 gitee-sync 云函数中转）**：更新器查询改 Gitee 镜像优先——源选择语义上"仅 Gitee 明确报有新版才采用"（镜像可能落后或未配置，Gitee 说没新版不可信，一律再问 GitHub），Gitee 命中后顺手查 GitHub 同 tag 资产作备源。下载重试链升级为主源 3 次失败自动换备源再 3 次（下载失败不回退是 tauri-plugin-updater 的硬伤，同类项目真机事故教训——Gitee 附件同步滞后时更新不再失败）。发版链路同步自动化：release.yml 末尾新增云函数中转步（GitHub Release 主包 → 香港 Region 云函数下载 → Gitee 发行版附件 + CHANGELOG 正文透传，secrets 未配置则跳过不阻塞发版）；只镜像主包——Gitee 单附件上限 100MB，browser 352MB 资产不镜像。另附 `resync-gitee.yml` 补传 workflow：发版后同步失败或镜像 tag 滞后时单独重触发（17 秒级，不重跑 8 分钟构建；云函数幂等，附件已存在跳过）。
- **`resync-gitee` 触发口令不对齐时的显式报错**：与 release.yml 的静默跳过不同，手动补传是显式意图，secrets 缺配置直接 error 让人看见。

### 修复

- **专属浏览器死会话致账号绑定失败且重试无效（4f6cba4）**：绑定拉起有头 Chrome 后手动关窗，Session 缓存残留（闲置看门狗未到点、感知不到进程死），再点「绑定/登录」对已关闭 WS 发 Page.navigate 报 "CDP 发送失败：Trying to work with closed connection"，且 bind 不走 op() 的失败丢弃路径、重试也无效。修复：ensure() 复用会话前补 child.try_wait() 存活检查（死即丢弃重拉，一处覆盖全部非 op 路径）；bind/show/unbind 改走 op_with（参数化自 op()），获得 reconcile 页面接管与失败丢弃的自愈语义。集成测试新增死会话自愈链（json/close 关唯一页 → 等进程退出 → bind 自动重拉）。

## [0.4.13] - 2026-10-29

### 新增

- **专属浏览器发帖/评论能力补全（browser_key 按键 + browser_upload 传图 + 输入 focus 自愈 + 快照操作栏前置）**：真机评估坐实 AI 在小黑盒上"能发帖但评论打不进字、带图帖发不了"——评论框是自定义受控组件（CDP 注入鼠标事件的原生 focus 不生效，insertText 落空）、缺键盘键（回车发送/退格纠错/全选替换做不了）、缺文件上传。四项补齐：①browser_key 走 Input.dispatchKeyEvent（enter/backspace/delete/escape/方向键/home/end/pageup/pagedown，modifiers 组合 ctrl+a 全选后输入即替换，也用于清空；文本键带 text、命令键 rawKeyDown，Puppeteer 同款语义）；②browser_upload 收 http(s) 图片/视频直链自动下载到桥缓存（魔数白名单 PNG/JPEG/GIF/WebP/WebM/MP4 + 25MB 上限，防错误页混入）或鹊桥目录内本地路径（canonicalize 前缀校验，防任意磁盘文件被诱导外传）→ DOM.setFileInputFiles 填进页面第 index 个文件框；③browser_type 带坐标时点击后先跑内置 focus 探测（elementFromPoint 向上找最近可编辑元素显式 focus，返回聚焦详情——仍是"固定脚本只插坐标"边界，未开放任意 JS）；④快照两修：可点判定放宽到最近交互祖先（组件库把点击挂父层，事件冒泡保证点子元素坐标行为正确），fixed/sticky 操作栏（顶栏/底部评论栏）改两轮遍历前置输出且先于文档流消耗预算（首版按文档序排队预算，DOM 尾部的底栏在预算耗尽后根本访问不到——集成测试当场抓住）。预设规则 23 补 key/upload 用法与发帖/评论操作流。

### 修复

- **看图工具（qq_get_message_images）上线起 404 全灭（13b71f6 引入）**：MCP 相对 endpoint 统一拼 /api/socialV2/ 前缀，桥却把看图路由挂在 /api/images/message——axum 对未匹配路由回 404 空 body，MCP 的 resp.json() 瞬时报 "error decoding response body" 毫无线索（从上线起全部调用 0 秒失败，AI 只能说"图又挂了"，五天后才定位）。修复：桥补 /api/socialV2/images/message 双路由（旧路径保留，存量 MCP 进程配新桥立即恢复）；新增守护测试遍历全部 MCP 工具按真实拼法打桥路由断言非 404（防两端路径约定再漂移）；顺带给图片下载补 error_for_status（QQ CDN rkey 过期回 403 错误页不再被 base64 成"图片"喂视觉模型，失败原因透传给 AI）。

### 变更

- **控制台 UI 简约现代化（信息架构 + 排版节奏 + 一致性 + 轻量对话框）**：总览页此前一根滚动轴挂 9 个区块，运行监控（状态/会话/日志）与低频回顾（花费/日记/反馈）混在同一层级——"显得不简约"的主因是信息架构而非视觉风格。四项收敛：①花费/AI 日记/AI 反馈三个低频面板独立成「回顾」页签（默认展开，切页补刷一次，不进 tick 轮询的既有约定不变），总览只留运行监控与账号绑定/迁移两类事务；②排版节奏拉层级（h1 17→19px、h2 13.5→14.5px、区块间距 18→20px，此前全站字号挤在 11~14px 一档无呼吸感）；③圆角归一为成文三档（`--r-box` 10 / `--r-mid` 8 / `--r-ctl` 6，此前 5/6/8/10 四值无规则，tag 的 5px 已并入 6），折叠面板标题去掉与 section 标题重复的蓝色竖条（层级信号由 h2 独占，summary 只留箭头）；④原生 `confirm`/`alert` 换应用内轻量对话框与 toast（桌面 Tauri 里原生弹窗样式出戏且阻塞渲染）——危险操作（清空反馈/解绑站点）确认键用与错误色一脉的深红底变体，默认聚焦「取消」，支持 Escape/遮罩关闭；`stopBridge` 的错误改走 toast。附窄窗口兜底：会话/黑话/花费三个长表容器横向滚动，列不再挤压换行。

## [0.4.12] - 2026-10-29

### 变更

- **记忆召回分层（唤醒注入瘦身，qq_memory_query 升级为全量详情）**：此前每次唤醒 prompt 全量注入记忆（话题/想法各 10 条 + 印象 10 人全文，`qq_memory_query` 只是注入内容的复读，查询无增量——记忆可见性 100% 押在注入上，这是"每次都得注入还费 token"的结构性原因）。现对齐业界分层记忆的召回分法（working 层注入、semantic 层检索）：注入只带索引——话题/想法各取最新 5 条正文、印象压缩成一行（共 N 人 + 最近互动 3 人名 + 查询指引），预期记忆块从典型 ~500 字压到 ~120 字；`qq_memory_query` 新增 `category` 参数（activeTopic/pendingThought/memberImpression，缺省全部）返回按类别全量详情（印象全部 50 人、话题/想法全部 20 条，带最后提及时间与过期剩余），"注入=索引、查询=全文"后减注入不丢信息。注入同时去掉相对时间（"X分钟前"——prompt 已有【当前时间】行，分钟级新鲜度模型用不上，只让每次注入字节必变）与想法 motivation 括注。顺修 `format_memory` 印象段按 HashMap 迭代序取人的非确定缺陷（改为按 lastSeenAt 降序）。附带唤醒 prompt 体量记账日志（`[prompt-size]`：total/memory/sticker/slang 各段字节数），跑一周攒真实配比后再裁决下一刀（骨架固定文案与记忆块孰为大头）。预设规则 8 与主动开话题段同步改写（印象全文查询指引）。发版前 preset 需随安装器重新部署到 `~/.dsh/agent-presets/`。

## [0.4.11] - 2026-10-28

### 新增

- **专属浏览器标签页治理（单页纪律 + 预算回收 + browser_tabs 工具）**：AI 刷资讯站时文章链接几乎全是 target=_blank，点一次漏一个标签页且无人回收，慢慢积到几十个拖垮浏览器。三层治理对标 ego-browser 的标签页设计（不换引擎、保隔离）：①注入脚本把带 target 的链接点击改写为当前页打开（同源 window.open 就地导航；跨源弹窗如 OAuth 登录刻意放行不误伤）；②每次操作前自检——活跃页失联自动接管现存页（一页不剩则新开空白页，替代原来丢会话整个重启浏览器）、页面超 3 个自动回收最老的非活跃页；③新增 browser_tabs 工具（列出/关闭标签页，close 异步确认真关完再报数，最后一页保底不关）。预设规则 23 同步补 browser_* 用法说明（操作流/登录态查询/管理员授权限定）。
- **账号绑定卡片展示账号详情**：绑定成功后刮取昵称之外新增头像与等级（localStorage 优先、DOM 兜底，结构化 JSON 返回兼容旧纯字符串），客户端卡片升级为 40px 圆头像 + 昵称 + Lv.等级，并加「个人主页」按钮直达站点个人页。

### 修复

- **更新器把 352MB Chromium 资产当更新包下载（v0.4.10 引入，严重）**：v0.4.10 起 Release 携带双资产，资产选择的 `ends_with("-win64.zip")` 会先命中 `queqiao-browser-<tag>-win64.zip`——更新器把 352MB 当更新包下载（慢网下数小时），下完解压出的还是 Chromium 目录而非三件套，apply 时三件套被改名后拷不进新文件（安装报废，重演竞态事故形态）。修复：精确匹配 `queqiao-<tag>-win64.zip`；带选择谓词回归测试（同时反证旧谓词确实先命中 browser 资产）。**v0.4.10 的在用安装须手动升级到本版**（其自带的更新器已损坏——鸡生蛋问题）。
- **Chromium 单例重启竞态（v0.4.10 浏览器功能引入）**：同一 profile 目录重启浏览器（无头↔有头切换、闲置关闭后再拉起都走这条路）时，垂死旧实例令新进程被 Chromium 单例机制委派后立即退出，残留的 DevToolsActivePort 指向已死端口——表现为"页面目标发现超时"卡 95 秒以上且无明确报错。现重启前显式 kill+wait 旧进程、启动前清残留端口文件、子进程提前退出立即报可操作的原因。

## [0.4.10] - 2026-10-27

### 新增

- **账号绑定（客户端总览「账号绑定」区块 + 站点注册表）**：把"绑个小黑盒账号"做成客户端一等公民——绑定 = 点按钮弹有头专属浏览器直达登录弹窗（内置脚本点开 `.login-btn`，不给模型任意 JS 的边界不破），扫码/验证码后客户端每 3 秒轮询登录态、成功自动变绿并刮取昵称（localStorage 用户缓存 + DOM 兜底）；解绑按 origin 清 cookie+localStorage（`Storage.clearDataForOrigin`，不碰 profile 里其他站点）。桥侧站点注册表（域名/登录页/会话 cookie 键/登录点击脚本/昵称脚本）——加站点=加配置不写代码，小黑盒是首条（会话判定 `pkey`/`heybox_uid`，与逆向社区抓包口径同源）。鉴权分层：bind/bind-status/unbind 走 console 令牌（管理操作），AI 侧另有只读 `browser_login_status` 工具（agent 令牌 + allowConvKeys）——AI 刷网页遇到未登录页可主动报告"登录态失效，去客户端重扫"。
- **专属浏览器（browser 十工具，AI 的独立 Chromium）**：给 AI 一只完全隔离的浏览器——独立进程、独立 profile（state/browser-profile，删目录=登录态清空）、CDP 只绑本机随机端口，用户日常浏览器/注册表/扩展零接触。能力面：导航/快照（DOM 压缩树，坐标+文字+可点标注，坐标直接喂点击）/截图（JPEG 进上下文）/点击/输入（中文 base64 经 CDP insertText）/滚动/后退/等待/登录显示（强制有头窗口，人在窗口里扫码，cookie 自动留 profile）。两层门禁同 tablet：注册期 browser.enabled=false 时九个控制工具不注册（仅 browser_status 探测），调用期会话令牌须命中 browser.allowConvKeys（默认仅管理员私聊）。无头/有头设置页可控（默认有头可监督），切换在下一次浏览器生命周期生效；懒启动 + 闲置自动关闭（默认 30 分钟）。进程内集成测试全链绿：本机 Chrome 无头跑通 导航→快照→中文输入→点击联动→截图 JPEG 魔数。**真机排查两坑入册**：①程序化 spawn Chromium 系浏览器 --user-data-dir 必须等号连写（两参数分离在本机静默卡死：进程活着但 profile 不初始化、DevToolsActivePort 永不出现，bash 终端启动却正常）；②DevTools /json/list 对 Connection: close 不总关连接，HTTP 客户端须按 Content-Length 精确读体（read_to_end 挂到超时）。专属 Chromium 以独立 Release 资产分发（主包不携带，升级不重下），资产发布前开发兜底顺序 browser/ 目录 → 系统 Chrome → 系统 Edge（Edge 无头对位置参数报 Multiple targets 拒启，仅最后兜底）。
- **鸿蒙平板控制（tablet 九工具，规格配套 MCP 落地）**：AI 可以看到并操作管理员的鸿蒙平板——截图（图像直接进上下文，本地留档最近 12 张）/ 读屏（dumpLayout 压缩成坐标+文字+可点可滚的紧凑树）/ 点击 / 滑动 / 按方向快滑（刷视频翻列表）/ 按键 / 输入文本（中文走 base64 解码防 shell 拆参）/ 开网页（仅 http/https）。能力面刻意收敛：不做 tablet_shell 或任意 hdc 命令（平板是主人物理设备，任意 shell 等于整台设备交给模型）。两层门禁与 Node 版同款：注册期 `tablet.enabled=false` 时八个控制工具不注册（不占 system prompt、不给误调机会，仅 `tablet_status` 探测可用）；调用期会话令牌反查后须命中 `tablet.allowConvKeys`（默认仅管理员私聊）。hdc 定位顺序：config 显式路径 → PATH → DevEco Studio 默认安装位置；每次调用重新解析（改 config 即生效）；串行闸防 hdc server 并发拒绝；全部带超时（hdc 卡死不拖垮桥）。真机动作待设备连接后验证（本机 hdc 3.2.0f 就位、设备离线时给出可操作指引）。

### 修复

- **双更新器竞态致换新扑空、客户端消失（2026-10-26 真机事故，根因修复）**：桥自动更新与客户端自主更新是两个独立执行者，却共用同一 staging 目录与同一 apply-update.bat——双触发时一方的"清旧 staging"掏空另一方刚下好的包，apply bat 拷贝扑空：三件套被改名后新件缺失、客户端退出不再回来。现按执行者隔离（客户端 update-staging-app/apply-update-app.bat，桥 update-staging/apply-update.bat）+ update.lock 跨执行者互斥（bat 执行完删除，20 分钟过期防死锁）；apply bat 全程写 update-apply.log（此前每步吞错，失败零痕迹）并加固 cmd 语法（括号块 && 串联与 timeout 在部分环境翻车，改三行独立 if + ping 等待）。
- **更新进度条"不动"观感（表层修复）**：下载失败只弹 toast，进度条区永久停在"准备下载… 0%"像卡死；连接期（首块 64KB 前）零反馈且连接重试最长可等 15 分钟无提示。现失败就地显示原因可重试、连接建立即发 0 进度帧、20 秒看门狗明示"在等首字节"、重试时复位速度基线；浏览器直开的控制台页点"立即更新"给出明确指引（此前抛 TypeError 留下冻住的进度条）。
- **更新面板的更新日志不解析 Markdown（v0.4.9 起）**：Release 正文恢复后，面板此前用 <pre> 纯文本渲染——标题/加粗/列表全部原样显示为井号和星号。改为极简 Markdown 渲染（标题分级/列表/加粗/行内代码/链接，先整体 HTML 转义再变换防注入），面板保持深色样式；以 v0.4.9 真实 Release 正文渲染验证（3 标题 + 10 条列表 + 加粗，无裸标记残留）。

## [0.4.8] - 2026-10-25

### 新增

- **AI 日记查看（总览页折叠区）**：此前日记只有 AI 工具面查询端点，用户无法自看；现展示近 90 天日记（最新在上，折叠头显示篇数与最新日期）。内容按纯文本渲染并统一转义。

### 修复

- **客户端退出后桥无痕死亡（v0.4.3 起）**：桥的 stdout 管道连着客户端，客户端退出/被杀后管道断裂，桥下一次打日志 `println!` 写失败直接 panic，且 panic 记录本身也要打印（二次 panic）——文件日志零痕迹、进程无声消失。日志改为文件先行 + stdout 容错；serve 任务退出原因落文件日志（原只写 stderr 无人捕获，控制台端口静默消失无从排查）。
- **总览"会话概要"恒显"暂无会话"（v0.3.1 起）**：UI 调错端点（想要会话列表却调单会话 status，其要求 conversationKey 无参必拒）；新增会话列表端点，真实会话的未读/近期/唤醒模式正常显示。
- **总览"运行日志"打开即空**：日志区纯靠实时事件流，桥先于界面启动、启动期日志必错过；新增日志尾部回放端点，界面打开与桥重启后自动补齐最近 150 行。
- **设置页人格卡恒"桥未连接"**：加载函数只在页面初始化调一次，桥未就绪即错过且无重试；桥上线自动补调。
- **selectModel 档位被拒即整轮失败**：降级重试条件补上 1210（Invalid API parameter——路由不认档位参数的另一形态），自动去档重试。
- 设置页档位下拉补 off（DSH 实际档位 off/low/high/max，此前 off 被过滤选不到）。

## [0.4.9] - 2026-10-26

### 新增

- **AI 反馈查看与闭环（总览页折叠区）**：此前 AI 用 qq_report_feedback 上报的问题只落文件、无处可看（闭环断裂）；提交侧补齐 Node 全语义（level 三档/限频 5 分 20 时/maxLength 截断/入库前敏感打码），控制台新增读/清端点与「AI 反馈」折叠区。
- **主动冒泡（proactive）接线**：core 有定时器与处理器、config 有整套参数，但从未有人调度——AI 永不主动开话题。现启动全量排程 + 触发后自重排（检查环常驻），判定改配置驱动（空闲阈值/概率/间隔），暂停期间不自主冒泡。
- **收藏表情看图**：qq_get_sticker_image 此前只回 URL（QQ preset 的模型看不了），现返回图片本体转视觉 image 块（魔数判格式、失败降级元数据）。
- **黑话自动提取管线（第二期）**：候选从此有自动来源——每会话滚动窗口攒群友普通消息（上限 80 条，/命令与自己发言不入窗），攒够 extractMinMessages（默认 10）且过冷却（默认 5 分钟）即派发独立 DSH 学习会话（learner preset、独立映射文件/工作区，preset fail-closed 与 404 重建由会话管理器承担）提取候选；回合全文经 mux 回流收集（观察者先于投递注册、mux follow 并入学习会话映射、投递前通知重连等跟随建立），解析用 Node 同款括号配平抠数组（防解释文字+[1] 干扰静默丢结果），同词条 count+1 合并去重证据不覆盖已有释义；busy 串行防并发写库，失败保留窗口稍后再试。extractMinMessages/cooldown/learnerPreset/workspaceTitle 四个配置从死字段转正。
- **黑话联网研究管线（第三期，功能域收官）**：候选释义不再靠人工——出现次数命中阈值（默认 2/4/8，可配）且超上次研究水位时，提取任务链式送独立学习会话联网考究（web_search/web_fetch 由 learner preset 侧工具承担，无工具时按语境降级 confirmed=false）；也可在词库页候选面板手动「送研究（选中）/研究全部候选」。研究结果仅 confirmed=true 的写回释义/用法/示例/风险/来源并记水位（**status 不动——转正仍须管理员确认**）；inferenceThresholds/autoResearch 两配置转正。
- **黑话词库审核面（控制台第三页「黑话」）**：此前 AI 用 qq_slang_submit 提交的候选词条永远停在 candidate、无任何转正途径（闭环断裂的核心）；新增 /api/slang 管理端点八件（列表/手动添加/编辑/批量确认/批量拒绝/单条捷径/批量删除/清空，agent token 一律 403），core 补批量状态流转纯函数（确认须 candidate 且有含义，拒绝可下架已确认）；UI 三态页签（候选/已确认/已拒绝）+ 批量操作 + 搜索 + 手动添加 + 编辑面板 + 注入参数（enabled/注入上限走 config 深度合并）。进程内集成测试（build_router 抽取 + tower oneshot）九步全链 + Playwright 浏览器全流程验证；顺手修掉黑话页初始化的 TDZ 隐患（showTab 先于 bridgeOnline 声明执行）。

### 修复

- **AI 日记/反馈/黑话页恒显"桥未运行"（7369cb3 引入，确定性必现）**：tick 循环里 bridgeOnline 置位在"桥转在线"翻转分支**之后**——翻转分支调用 refreshDiary 等低频面板时全局标志仍为 false，面板内部按它门禁直接渲染"桥未运行"返回；而日记/反馈/黑话不在每 10 秒常规刷新清单（低频回顾面，防重渲染打断阅读），错误状态永久卡住，桥重启再翻转又踩同坑。修复：标志置位先于翻转分支（wasOffline 局部快照判断），tick 与 visibilitychange 两处同改；mock 桥 + Playwright 模拟"桥转在线"时序验证日记渲染真实内容。
- **更新面板恒无更新日志（v0.1.0 起全部版本）**：release 工作流上传产物时从未给 Release 写 body，更新检查（桥/客户端）读到的发布说明恒为空串——面板只剩版本号和日期。组包步骤现从 CHANGELOG.md 提取本版本段落（新增/修复明细）写入 release-body.md 并随上传带上；下次发版起生效，历史 Release 的 body 需另行补写。
- **发送链敏感审计缺失（安全）**：v2 工具发送此前只有白名单+频率两道闸，模型被诱导可把本机路径/凭据特征发进群；现移植 Node SENSITIVE_RE（命中即 403 整条拦截）+ 已知 agent token 出站打码，正则与 Node 原版 21 用例对拍一致。
- **死配置接线与误导默认值**：deny 黑名单/allowAllWhenEmpty 此前全库无消费（现统一准入判定 + allowAllWhenEmpty 动态注册会话）；pricing.models 自定义价目表现在生效（换中转模型费用折算不再走兜底价）；连发间隔改吃 send 节配置（长间隔概率/区间/maxGapMs，此前硬编码 600-1500ms）；voice.asrEnabled/autoReadback 未实现改默认关；slang 学习参数等未消费字段补注释标明。

## [0.4.7] - 2026-10-25

### 修复

- **设置页保存必报"JSON 解析失败"（v0.4.3 起 UI Tauri 化即带）**：桥的 CORS 中间件只挂在工具 API 路由上，`/api/config` 所在的控制台路由 merge 后没有覆盖——客户端 webview 跨域拉配置被浏览器拦截，设置页恒空表单、保存解析空串报错；同页其他面板正常，长期被掩盖。现在 merge 后统一再盖一层 CORS 全路由覆盖。
- **设置页三层兜底**：保存时 JSON 基底为空/损坏则先从桥现拉配置重建再续存（表单已填值不丢）；轮询检测桥从离线转在线自动补调配置加载（原只在页面初始化时调，启动竞态错过即永久空表单）；加载回填加判空防御。拉不到配置时报错文案改为指向真因（"桥未连接——请先启动桥再保存"）。

## [0.4.6] - 2026-10-25

### 新增

- **二代仿真工具面全量对齐（18 → 45，与 Node 版逐一对拍补齐）**：P0 互动七件（引用回复/连发/拍一拍/表情回应/撤回/看图/合并转发）；P1 九件（偷图收藏/URL 入库/备注、日记读写（每日一次，格式兼容既有数据）、群成员/群档案/群历史、Q 版形象）；收尾十一件（等待新消息（静默判定两态）、会话状态摘要、群列表、反馈上报、语音三件（TTS 合成/语音库/清单，默认关）、发送变体、自己最近消息）。全部带频率护栏（每分钟 8 条/每小时 60 条，超限 429）。
- **客户端自主更新（桥挂了也能升级）**：更新面板（新版本号+发布日期+更新日志全文）、实时下载进度（速度+百分比+已收/总量）、下载完成自动换新重启。下载走 GitHub API asset 端点（国内网络下载域常断，API 域通）带三次重试。
- **自动更新开关**：设置页可关闭桥的定时自动检查/升级（热更即时生效），手动升级始终可用。
- **DSH 端口漂移自动跟随**：DSH 每次重启监听端口必变，此前需重启桥跟随；现在 mux 重连失败自动重探测（扫进程端口逐个验证）并切换，真机验证 DSH 重启后桥 6 秒内自动重连。
- **排障工具对**：`dump_workspace`（真调 DSH 打印 ok/error/value）、`mux_probe`（旁观事件流原始帧）、`update_drill`（更新链全流程演练）。

### 修复

- **升级/安装的 MCP 注册只写 web 档**（2026-10-25"AI 不回消息"总根因治本）：DSH 桌面版读 desktop 档，存量用户该档残留 Node 版旧注册（脚本已停用）导致 AI 全工具失败静默待命。现在两档都写、幂等清理 Node 旧块、保留用户自配条目。
- **新会话投递必失败（两层）**：agent 目录未预建被 DSH 拒绝；相对路径直传被 DSH 按自身工作目录解析成不存在路径。另修 RPC 业务错误被吞成"缺 workspaceId"。
- **OneBot WS 断连后桥变植物人**：读循环静默退出，进程/控制台全正常但消息无人收且零日志——改为退避重连全程落日志。
- **mux 重连三处静默失败无日志**（鉴权/连接/断连），观测黑洞全补。
- **升级脚本不自更新、迁移输出全乱码（GBK/UTF-8）、表情回应参数名（emoji_id）** 等。

### 变更

- **客户端 UI 系统化重做**：视觉系统（accent 收权、状态反馈三态、空态结构化、对比度上调）；信息架构按使用频率分层（迁移/花费折叠沉底、日志上移、检查更新归位标题栏）；功能语义修正六项（保存条只在设置页、sessionCwd 补表单入口、日志清屏、未保存提醒等）。
- **移除 serde_yaml + unsafe-libyaml 依赖链**（手写固定路径提取替代，语义测试等价）。

## [0.4.5] - 2026-10-25

### 新增

- **DSH 基址运行中自动重探测**：DSH 每次重启监听端口必漂（真机连漂四次），此前仅启动期有端口自适应、运行中只能重启桥跟随。现在 mux 重连的失败路径自动触发"扫进程端口逐个验证"并切换共享基址，事件流与 HTTP 投递一并跟随；真机验证 DSH 重启后桥 6 秒内自动重连、全程不重启。
- **排障工具**：`queqiao-dsh` 新增两个 example——`dump_workspace`（真调 workspace/create 打印 ok/error/value 全貌，`--prompt` 直投、`--delete` 清理误建）与 `mux_probe`（旁观 remote.mux 帧流，打印入站原始帧与快照）。本版多项修复即靠它们拿到决定性证据。

### 修复

- **OneBot WS 断连后桥变"植物人"**：读循环在断连时静默退出任务——进程、控制台、看门狗探测全部正常，但消息从此无人收且日志零痕迹。改为断连退避重连（5s 起翻倍封顶 60s），断开/重连/失败均落日志。
- **mux 重连三处静默失败无日志**（鉴权失败/WS 连接失败/断连）：观测黑洞，掉线后 UI 一切"正常"而事件永远不来，真机只能靠 netstat 反推——全部补日志并接入上述重探测。
- **新会话投递必失败（两层）**：workspace/create 前不建 agent 目录被 DSH realpath ENOENT 拒绝（迁移清单不迁 agents/，旧会话靠映射复用掩盖）；且 agent 目录相对路径直传 DSH——DSH 按自身 CWD 解析，目录建好仍失败（Node 版恒绝对路径，Rust 翻译丢失）。另修 RPC 业务错误被吞成"缺 workspaceId"（真因藏在 value=null 后面，日志只见现象）。
- **升级脚本不自更新**：安装目录 `scripts\upgrade.ps1` 永远停留旧版，新版升级逻辑永不生效（清单不含自己）；补自拷。
- **迁移输出回显全乱码**：PS5.1 默认 GBK 控制台编码被客户端按 UTF-8 解码（文件 BOM 与进程 stdout 编码是两回事）；脚本开头切 UTF-8 输出，`pick_folder` 中文路径同款隐患一并修。

## [0.4.4] - 2026-10-24

### 修复

- **一键启动恒等"OneBot 服务就绪"直至 5 分钟超时**（v0.3.1 引入，v0.4.3 一键启动链放大成全程阻塞）：就绪探测只认桥 config.json 的 `snowluma.httpUrl`，而该键从未被写入（安装脚本只写 homeDir、桥 discover 也不回写）——OneBot 明明监听 127.0.0.1:3000（WebUI 显示正常、TCP 实测可达），卡片恒显"未就绪"、桥始终不被拉起。桥本体不受影响的原因是 discover 走 SnowLuma per-account 文件，与客户端探测源两套数据。探测目标改为两级：显式 `httpUrl` 优先（尊重用户手填），缺位回落读 `config/onebot_<uin>.json` 的 httpServers[0]（与桥 discover 同源）；顺带修 `httpUrl` 写 `localhost` 恒假阴——SocketAddr 只认 IP 字面量，原实现直接 parse 必败，现走系统解析。
- **点"从 Node 版迁移"报"未找到迁移脚本"**（v0.3.1 引入）：客户端按钮硬依赖安装目录随包的 `migrate-from-node.ps1`——新装链与发布包都带它，但两条升级链（upgrade.ps1 手动升级、自动更新 apply-update.bat）都不补，早期安装后一路升级上来的目录永远缺。两条链都已补上（存在即拷，ps1 无运行锁）。

## [0.4.3] - 2026-10-24

### 新增

- **SnowLuma 一键代为启动**：A 档授权原文明确含"在用户本地安装、启动和运行"（此前按授权下达前的旧裁决自我设限）——一键启动检测未运行时代拉官方 launcher.bat（官方形态运行、不注入不修改）；QQ 登录与 OneBot 开启仍需在其窗口/WebUI 完成；停止/重启不做（授权未提及，从紧）。
- **SnowLuma 迁入安装目录**（A 档："与 Node.js 一同部署到客户端目录"）：upgrade 检测 homeDir 在安装目录外时询问迁移（默认迁：停锁目录实例 → 移动 → config 更新；已有副本仅指过去；可保持原位）——安装/启动/数据归拢一目录。

### 修复

- **客户端"检查更新"必报 `res is not defined`**（v0.4.1 引入）：直查改造把 `const res` 挪进浏览器回落分支的块级作用域，漏删旧检查行 `if (!res.ok)`——Tauri 客户端走直查分支时该变量未定义必抛 ReferenceError（GitHub 请求本身成功，死在结果处理上）；浏览器回落路径 res 有定义而正常，掩盖了三版。已删残留行并用 Node 提取函数真跑五分支场景验证。
- **SnowLuma 状态假阳**：探测命令行含 homeDir 明文，双开客户端时互相命中对方探测进程致 UI 假显示"运行中"（真机抓到）——匹配排除 powershell 自身。
- **浏览按钮闪 PowerShell 窗**：CREATE_NO_WINDOW 只隐藏控制台宿主，WinForms 对话框不受影响（原"对话框须可见故不加"为错误推理）。

## [0.4.2] - 2026-10-24

### 新增

- **迁移目录改系统对话框选择**：总览页迁移区块加「浏览…」按钮（WinForms FolderBrowserDialog，与安装器同款、零新依赖），迁移主按钮升为实心。
- **模型切换改级联下拉**：设置页 DSH 三项从手填输入框改为 select——提供方（目录列出）→ 模型（按提供方过滤、无思考档位模型标注）→ 思考强度（按所选模型目录声明收敛，路由别名只剩 none——从根源杜绝选不支持档位致 selectModel 连锁失败）；保存即热生效；桥离线时占位提示手填 config.json 兜底。

## [0.4.1] - 2026-10-24

### 修复

- **桥因 SnowLuma 缺位启动即崩**（真机日志曾积 5 条同款 panic）：discover 从失败即 panic 改为 30 秒等待重试（无限循环、每轮重扫账号配置）——升级重启/开机自启常早于 SnowLuma，此前每次启动死在同一步；账号未开 WS（OneBot HTTP 可用但 wsServers 缺失）纳入同一路径，补开 WS 后自动继续。
- **检查更新依赖桥在线的死锁**：客户端新增 `check_update_direct` 直查 GitHub（复用桥的版本比较逻辑），UI 优先客户端直查、浏览器直开控制台页回落桥端点；桥挂了升级入口恰恰必须可用。发现新版但桥未运行时明确提示"先启动桥再点一次检查更新即可开始下载"。

## [0.4.0] - 2026-10-24

Node 版功能对齐大版本：12 个功能域补齐（两轮按序 + 长尾），桥从"大脑完整"推进到"功能面基本对齐"。MCP 工具面 11→18。

### 新增（功能域）

- **人格卡完整消费链**：唤醒 prompt 注入角色名（current-role.json，perConv 按会话覆盖）、`qq_get_prompt` 返回全文卡（小节按〔一代〕/〔二代〕标记筛选、一代指令兜底过滤、回复示例空格转逗号、名字净化防路径穿越）；设置页人格卡下拉一键切换即生效。
- **表情包完整链**：唤醒 prompt 注入策略与常用摘要（跨会话"资料非指令"安全框定）；查/看图/记认知/发送 4 工具；**QQ 收藏同步**（fetch_custom_face_detail 三关校验防空数组清库、AI 认知保留、complete 才清理已删）——本地库由迁移静态快照变为活性数据。
- **黑话注入全链**：每条投递带当前时间行 + 已确认黑话表（HTML 转义 + CQ 码中文化防提示词伪造）；库损坏原文另存 `.corrupt-*` 拒绝写入（词条不可复现）；查询/提交工具。
- **413 历史超限退役重投**：识别 → 退役 DSH 会话（桥侧记忆保留）→ 3s 重投 → 10min 冷却防循环；重投绕频率判定（失败回合已退配额，再吃频率窗会把修复死锁在冷却里）。
- **瞬时错误退避重投**：503/限流类 8s/20s 静默重投最多 2 次（绕频率同上），用尽才亮群友；成功回合清零。
- **会话管理 selectModel 生效链**（此前完全缺失）：投递前按签名缓存钉选 provider/model/effort；effort 为 none 不带字段（路由别名模型）；不支持档位自动降级去档重试（Node 旧日志 112 条同错根因）；配置热更后下一条消息重选；模型目录与会话重置端点；设置页 provider/effort 输入。
- **花费记账面**：DeepSeek 官方口径计价（三桶分计、峰谷 2 倍、2026-2027 节假日表）；总览花费卡片（累计金额/近 24h/会话榜点击下钻回合明细）。
- **看门狗**：客户端 30s 探测三件套（桥用控制台口 TCP 探活专抓"进程活着但 HTTP 卡死"），防抖判挂、告警直发管理员私聊**不经桥本身**；重启不接管（SnowLuma 授权边界）。
- **活跃成员统计**：`qq_get_active_members`（近期谁在说话/条数/管理员标注）。
- **工具调用审计**：mcp 转发层 call/result 流水（token 打码），桥查询/清空端点（仅控制台），与 Node 版流水同文件同形状可续读。
- **迁移入口 UI**：总览页「从 Node 版迁移」区块（随包 migrate 脚本、输出回显）。

### 修复

- 客户端 UI 周期性冻结（WMI 组件查询占主线程 → async + spawn_blocking；轮询 10s 且窗口隐藏暂停）；轮询闪终端窗（CREATE_NO_WINDOW）；浏览器直开控制台页 JS 判空。
- upgrade.ps1 MCP 注册幂等（pattern 不含 queqiao 致每次升级追加重复块，真机曾积 4 块；现全局替换去重）。

### 定界说明（无需迁移项）

- web 搜索 / PC / 平板远控：preset 生态独立 stdio server（DSH 直接 spawn），与桥零耦合，Rust 桥切换后照常工作。
- 语音（qq_speak 系统 TTS）：桥侧功能、默认关闭，延后到 0.4.x。

## [0.3.4] - 2026-10-24

### 新增

- **升级收尾自动重启**：检测到鹊桥在跑则询问（回车默认执行）退出全部旧进程并启动新版——**严格恢复升级前状态**：客户端+桥都在跑则一并恢复；桥被手动停了则重启客户端但桥保持停止（一次性标记 `state/bridge-autostart` 传递，客户端读后即删，平时正常启动默认拉桥不变）；只有桥在跑则只重启桥；都没跑则不启动。启动失败有兜底提示（进程已退不能让用户面前全停）。

### 修复

- 发布包内说明文件改英文名 `INSTALL-NOTES.txt`（PS5.1 Compress-Archive 不打 UTF-8 文件名标志，原中文名"安装说明.txt"在非中文系统解压乱码；内容仍为中文）。

## [0.3.3] - 2026-10-23

### 修复

- **发布包 upgrade.bat 报 `could not find Cargo.toml`**：`scripts/upgrade.ps1` 的发布包布局检测残缺——`$shipped` 消费端在、定义端缺失（v0.2.1 加布局检测时未完整同步到升级脚本），且第 1 步仍无条件 `cargo build`。现与 install.ps1 同款：zip 布局（脚本根 ≥2 个 exe）直接复制、零 Rust 依赖。连带修同文件两处：`Read-Host` 无 null 防护（PS5.1 非交互 `.Trim()` 崩溃，v0.2.1 同类坑未同步）；`Test-Path (PatchFile)` 缺 `$` 的命令调用错误（此前一直被构建失败掩盖、从未执行到）。模拟 zip 布局真机全链验证通过（跳过构建/复制/MCP 注册/启动指引）。
- **升级须手输安装目录**：upgrade 自动探测已有安装——四级链（HKCU 注册表登记 → 运行中进程路径 → 桌面快捷方式 → 常见位置），候选须含 `queqiao.exe` 才认，都无才交互询问；install 收尾写 `HKCU\Software\QueQiao\InstallDir` 登记（存量安装无登记，靠进程/快捷方式覆盖）。真机验证命中运行中客户端所在真实目录。
- **升级覆盖运行中 exe 撞锁**：探测靠运行中进程定位安装目录、复制却撞同一进程的写入锁（Windows 运行中 exe 不可覆盖只可改名）——直拷 `IOException` 时旧文件转 `.old` 再落新版（与桥自动更新 apply 同技巧），运行中进程不受影响、重开即新版；`.old` 静默清理，仍被占用则下次升级再清。真实锁场景（运行中副本占文件）验证交换三态全过。

## [0.3.2] - 2026-10-23

### 修复

- **自动更新不覆盖客户端**：apply 清单只交换 `queqiao.exe` / `queqiao-mcp.exe`，`queqiao-app.exe` 不在其中——桥自动升级后界面停在旧版，总览页/一键启动/检查更新等 UI 永远不更新。现客户端一并交换（运行中 exe 可 rename，Windows 锁删除不锁改名；客户端退出后重开即新版），`.old` 清理同步覆盖三个 exe。
- **更新检测只查一次**：仅在桥启动时检测，长跑不重启的桥永远发现不了新版——改为启动查一次 + 之后每小时轮询（tag 去重防重复下载，失败静默）。

## [0.3.1] - 2026-10-23

### 新增

- **客户端总览页 + 一键启动编排**：控制台分「总览 / 设置」两页签。总览页含三件套状态卡片（DSH / SnowLuma / 桥）、一键启动（**DSH** 未跑自动拉起——定位 `LOCALAPPDATA\Programs\DeepSeek*` 主程序独立运行；**SnowLuma** 按 EULA §5.4 授权边界只探测不代劳——未就绪时打开所在目录提示双击 launcher.bat，轮询 OneBot HTTP 口就绪；**桥**等依赖就绪后自动起，避开 discover 阶段 SnowLuma 缺位即退出的行为）、会话概要表（未读 / 近期消息 / 唤醒模式实时读控制台 status）、常显运行日志。配置表单收进设置页签。
- **检查更新入口**：总览页按钮 + `POST /api/update/check`——立即查 GitHub latest release，发现新版弹出版本号与更新内容，并汇入既有自动下载 / 空闲应用链路（应用时机仍全自动，不做手动强制）。
- **版本号常显**：客户端经 `app_version` 命令自报版本（桥与客户端同版本发布），不再依赖桥在线。
- **安装器 DSH 基址探测**：试默认 3080 不通则扫 DeepSeek/dsh 进程监听口逐个验证（与桥 port.rs 同源逻辑）；生成 config 直接写真实基址（原硬编码 3080）；已有 config 的 baseUrl 探活失败且探得可用口时自愈替换；DSH 未运行时安全降级（默认 3080 + 桥启动自动扫提示）。
- **SnowLuma 安装位置与回填**：全新下载装进用户所选安装目录（原固定 `%USERPROFILE%\SnowLuma`）；已有 config 空白 homeDir 自动补填本次检测到的路径（文本级插入/替换，防 200 键 JSON 往返重排，非空不覆盖）；已有 SnowLuma 部署不自动移动（可能正被运行或被 Node 版桥引用）。

### 修复

- **桥启动 panic**（第 4 次 runtime-in-runtime）：`OneBotHttpClient` 构建（reqwest blocking client）一直在 `run()` 异步函数体内，debug 构建实测必崩、release 侥幸存活（tokio 1.54.1 安全补丁后 drop 语义趋严）——挪入同步 discover 阶段构建、经 `Setup` 传入。
- 浏览器直开控制台页 JS 静默中断（`window.__TAURI__` 未判空）；桥内嵌控制台页与 Tauri 客户端页原为两份 HTML 存在漂移隐患——单源化（共用 `queqiao-app/ui/index.html`），浏览器模式自动降级提示。
- 控制台页加载容错：桥未连接时状态栏明确提示，不再整页空白。

## [0.3.0] - 2026-10-23

### 新增

- **轻量记忆域（迁移数据的完整消费链）**：三类记忆——进行中的话题（activeTopic，24h 过期、追加刷新）、想说还没说的（pendingThought，2h TTL）、对群友的印象（memberImpression，按人 trait 去重、50 人上限淘汰）。桥工具 API 新增 6 端点（memory / memory-append / memory-remove / memory-clear / recent-messages / message-detail）；MCP 工具面 6→11（新增 `qq_memory_append` / `qq_memory_query` / `qq_memory_remove` / `qq_get_recent_messages` / `qq_get_message_detail`）。唤醒 prompt 自动注入记忆块（【进行中的话题】【你想说但还没说的】【对群友的印象】），DSH 侧可随时回看近消息与消息详情。
- **Node 版桥迁移清单补全**：`migrate-from-node.ps1` 补 `state/tool-calls.jsonl`（工具调用审计流水）与 `state/qq-activity.log`（活动历史）——现 15 项，覆盖 config、DSH 会话映射、唤醒状态、社交消息流水、日记、记忆、表情包、黑话、花费记账与全部人格卡。配合记忆域，迁移后数据即刻可消费：实测迁移起桥后记忆查询可读出 Node 版积累的话题与群友印象，并随唤醒 prompt 注入。

## [0.2.1] - 2026-10-23

### 新增

- **日志与观测**：桥日志双写 stdout + `state/bridge.log`（2000 行轮转、单行截断、敏感值脱敏、本地时间）；崩溃捕获（panic 落日志）；会话活动流水 `state/activity.log`（消息/唤醒/发言事件，回溯 AI 行为用）；**一键诊断包**（控制台「导出诊断包」按钮——日志双份+版本+脱敏配置+会话概要单 JSON）。
- **安装体验**：SnowLuma 下载进度条与百分比；SnowLuma 三段式发现（参数/config homeDir/常见位置扫描/交互询问，不再单一固定目录）；安装目录交互式选择。
- **Node 版桥迁移**：`migrate-from-node.ps1` 一次性带走 config、DSH 会话映射、唤醒状态、日记、表情包、黑话、花费记账与全部人格卡。
- **安装器体验**：目录选择前置到第 0 步并使用系统文件夹选择对话框（取消回退手输）；安装器与配套文件（install/upgrade/migrate/preset）收尾迁入安装目录；桌面快捷方式「鹊桥 QueQiao.lnk」；安装完成询问「是否立即启动」（回车即启动桌面客户端）；**发布包（zip）布局直接部署自带 exe——全程无需 Rust 工具链**（源码布局才本地构建，install/upgrade 双脚本自动识别）。

### 修复

- 桥运行时 panic（自动更新通道在事件多路复用中被重复消费）；首次向导与升级部署的 preset 源路径错误；Windows PowerShell 对无 BOM UTF-8 脚本的 ANSI 误读（安装器/迁移器均补 BOM）；安装器三段式发现的空串崩溃（InstallDir 未定时的 Join-Path 空基目录、非交互场景 Read-Host 返回 null）与第 0 步目录选择的函数先使用后定义报错（三处均为 v0.2.1 用户实测报告，均已修）。

## [0.2.0] - 2026-10-22

### 新增

- **Tauri 2 桌面客户端（queqiao-app）**：窗口设置 UI（复用控制台页）、桥子进程编排（启动/停止/日志流/崩溃可见）、系统托盘（关窗隐藏到托盘、桥继续跑、退出杀桥）。桥作为独立子进程——桥崩溃不拖垮 UI。授权边界：客户端不加载 SnowLuma 专有组件，仅编排官方发行包进程。
- **设置 UI**：首次运行浏览器向导（无 config 自动弹浏览器，保存即启动）+ 日常控制台热更（`http://127.0.0.1:3100`）——常用项表单化、全量 JSON 高级视图、保存经 serde 校验。配置不再是用户门槛。
- **自动更新**：启动异步检测 GitHub Releases 新版 → 打印更新内容 → 自动下载 staging → 会话空闲时自动应用并重启（rename 化解 Windows 文件锁）。
- **升级部署更名**：setup → upgrade（名实相符）；安装目录交互式选择。

## [0.1.1] - 2026-10-22

### 新增

- **自动更新**：启动后异步检测 GitHub Releases 新版本——发现即打印版本号与更新内容，自动下载 staging；会话**全体空闲时**（无回合/无在途 prompt/无待发窗口，不打断会话）自动应用并重启。Windows 文件锁以 rename 化解（运行中 exe 可改名不可删除，旧文件转 `.old`，下次更新清理；`queqiao-mcp.exe` 即便正被 DSH 运行同样处理，DSH 下次 spawn 自然用新版）。检测/下载失败静默降级，不影响运行。
- **一键安装（双击入口）**：`install.bat`（全新安装）/ `upgrade.bat`（升级部署）——绕开"双击 .ps1 记事本打开"与执行策略墙。
- **preset 随仓库分发**：`dsh/agent-presets/`（qq-chat / qq-chat-v2）入库，安装器部署到 `~/.dsh/agent-presets/`——修复全新安装闭环缺口（此前 preset 只在 Node 版桥，外部用户会被 fail-closed 挡在会话创建外）。
- **install.ps1 总入口安装器**：DSH 官方渠道引导 → SnowLuma 从官方 Releases 自动下载原样安装（A 档授权形态）→ preset 部署 → 构建 → 交互式生成最小 config.json → MCP 注册；每步先检测、已装即跳过、可反复运行。

## [0.1.0] - 2026-10-22

首次公开发布。QQ ↔ DeepSeek Harness（DSH）桥接的 Rust 实现：核心链路全通、实机验证过，工具面与配套设施在按域补全。

### 核心链路（M1~M4 主体）

- **queqiao-core**（决策内核，零 IO）：唤醒防卡死（回合租约/暂存兜底）、瞬时错误重投与 413 历史超限分流、失败退配额、频率窗口、唤醒优先级与合批、触发判定八级链、日记三路径、回合生命周期与 noAction 重置、每会话策略路由（session_router）、多引擎搜索解析与聚合、「话说一半」判定；`decide` 主决策函数把规格的七条迁移红线全部在决策层组装。
- **queqiao-dsh**（DSH 协议）：浏览器会话 Cookie 离线铸造（HMAC）、斜杠 RPC 信封（args 按方法包装、requestId 自动补）、inbox 投影解析（0.2.0 形状、旧 queues 显式拒绝）、回合收集状态机、端口自适应、鉴权状态机（铸造优先、401 策略切换、回环闸门）、remote.mux 事件流状态机（follow 跨重连重放、快照隔离、流错误分级）。**真实 DSH 实例冒烟通过**（端口 3080→扫描发现、铸 Cookie 鉴权、mux 连接）。
- **queqiao-onebot**（OneBot v11 客户端）：事件强类型反序列化（含心跳 `status.good` 权威信号）、消息段构造、`file` 字段白名单、per-account 双 token 自发现与端点写回、HTTP 调用与 WS 事件流。**真实 SnowLuma 收发冒烟通过**（账号发现、心跳 good、自发消息）。
- **queqiao**（bin 编排）：config.json 强类型加载与深度合并默认（兼容 Node 版形状）、状态持久化（白名单式序列化：运行时字段绝不落盘）、编排器（代际定时器轮 + decide 驱动）、DSH 会话管理（preset fail-closed）、mux 回流决策、唤醒 prompt 文本构造（Node 版逐字转译）、seq 水位与持久镜像回写。**主程序实机三线并行运行**。
- **queqiao-mcp**（MCP 工具面）：stdio JSON-RPC（initialize/tools/list/tools/call）、注册期过滤、桥 HTTP 薄转发；桥侧工具 API 宿主（axum，六层校验链前三层 + status/prompt/unread/send-message/mark-read/set-wake-config 六端点）。

### 工程与合规

- 209 项契约测试全绿；clippy `-D warnings` 零告警（含特性组合）；
- 一键部署脚本（release 构建 → dist 布局 → DSH preset 托管块替换）；
- SnowLuma A 档书面授权取得并存证（`AUTHORIZATION.md`）：独立客户端公开、脚本部署、与 Node.js 同目录部署；不镜像、不打包分发、不修改原生组件为永久红线；
- MIT LICENSE 与第三方依赖许可声明（181 项依赖全部为宽松许可）。

### 已知限制（WIP）

- MCP 工具面为核心子集（6/45），其余按域补全；
- 控制台面板、看门狗、表情包、语音、记忆/角色卡注入未开始；
- 与 Node 版行为对拍（M5）未开始——切换生产前须完成。
