# 鹊桥（QueQiao）一键安装器——总入口
# 用法：powershell -NoProfile -ExecutionPolicy Bypass -File install.ps1
#
# 流程（每步先检测、已装即跳过，可反复运行）：
#   1. DSH（DeepSeek Harness）：检测 ~/.dsh；未装则打开官方渠道引导安装（DSH
#      需账号与安装向导，无法无人值守），装好后按回车继续。
#   2. SnowLuma：检测用户指定目录；未装则尝试从官方 GitHub Releases 下载**原样
#      发行包**解压安装（A 档授权形态：仅官方渠道、不修改、不镜像）。上游仓库
#      2026-11 起已非公开、Release 对外 404——渠道不可达时提示自备，不代为分发。
#   3. preset：把仓库 dsh/agent-presets/（qq-chat / qq-chat-v2）部署到
#      ~/.dsh/agent-presets/。
#   4. queqiao：构建 release + dist 布局。
#   5. config.json：交互式生成最小可用配置（已存在则跳过）。
#   6. MCP 注册：cordis.patch.yml 写入 queqiao-mcp 条目。
#
# 升级部署（已装过全部依赖）用 upgrade.bat / scripts/upgrade.ps1。
#
# ⚠️ SnowLuma 需人工完成两步（脚本无法代替）：登录 QQ、开启 OneBot 服务；
#    脚本在最后会提示并等待。

param(
    # 鹊桥安装目录（exe/config/state 的家）。未传时交互式询问（回车采用
    # 缺省 %LOCALAPPDATA%\QueQiao，或输入任意路径）。
    [string]$InstallDir = '',
    # SnowLuma 安装目录（未传时扫描常见位置 → 交互询问 → 尝试下载安装的兜底目录）。
    [string]$SnowLumaHome = $env:SNOWLUMA_HOME,
    # Node 版桥路径（可选：迁移已有 config/state）。
    [string]$NodeBridge = $env:QUEQIAO_NODE_BRIDGE
)
$ErrorActionPreference = 'Stop'
# UTF-8 无 BOM 写入：PS5.1 的 Set-Content -Encoding UTF8 / Out-File -Encoding utf8 均带 BOM，
# dsh 的 YAML/JSON 解析器不认 BOM（2026-11-06 cordis.patch.yml 解析报错根因，勿改回）。
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
# install.ps1 在仓库根（Release zip 里在安装根）：RepoRoot 即脚本所在目录。
$RepoRoot = $PSScriptRoot

$DshHome = if ($env:DSH_HOME) { $env:DSH_HOME } else { Join-Path $env:USERPROFILE '.dsh' }
$Profile = if ($env:DSH_PROFILE) { $env:DSH_PROFILE } else { 'web' }

function Write-Step($n, $msg) { Write-Host "`n== $n/6 $msg ==" -ForegroundColor Cyan }
function Write-Ok($msg) { Write-Host "  $msg" -ForegroundColor Green }
function Write-Info($msg) { Write-Host "  $msg" -ForegroundColor Yellow }

# ── 0. 选择安装目录（最先做：后续 config 扫描与 SnowLuma 发现都依赖它）──────
Write-Host "`n== 0/6 选择安装目录 ==" -ForegroundColor Cyan
$defaultDir = "$env:LOCALAPPDATA\QueQiao"
if (-not $InstallDir) {
    # 系统文件夹选择对话框；取消/关闭则回退手输。
    Write-Host "  在弹出的窗口中选择安装目录（exe、config、state 都住这里）：" -ForegroundColor Yellow
    Add-Type -AssemblyName System.Windows.Forms | Out-Null
    $dialog = New-Object System.Windows.Forms.FolderBrowserDialog
    $dialog.Description = '选择鹊桥安装目录'
    $dialog.SelectedPath = $defaultDir
    $ownerForm = New-Object System.Windows.Forms.Form -Property @{ TopMost = $true }
    $shown = $dialog.ShowDialog($ownerForm)
    if ($shown -eq [System.Windows.Forms.DialogResult]::OK -and $dialog.SelectedPath) {
        $InstallDir = $dialog.SelectedPath
    } else {
        $answer = Read-Host "  未选择目录。直接回车 = 缺省位置 [$defaultDir]，或输入路径"
        $trimmed = if ($null -ne $answer) { "$answer".Trim() } else { '' }
        $InstallDir = if ($trimmed) { $trimmed } else { $defaultDir }
    }
}
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Write-Ok "安装目录：$InstallDir"

# ── 1. DSH ────────────────────────────────────────────────────────────────────
Write-Step 1 'DSH（DeepSeek Harness）'
if (Test-Path $DshHome) {
    Write-Ok "已检测到 $DshHome"
} else {
    Write-Info '未检测到 DSH。请从 DeepSeek 官方渠道下载安装 DeepSeek Harness'
    Write-Info '（桌面端或 CLI 均可），启动一次完成初始化并配置模型。'
    Start-Process 'https://www.deepseek.com'
    Read-Host '  安装并初始化完成后，按回车继续（Ctrl+C 退出）'
    if (-not (Test-Path $DshHome)) { throw "仍未检测到 $DshHome——请确认 DSH 安装完成" }
    Write-Ok "已检测到 $DshHome"
}

# DSH 基址探测：业务口常态漂移（默认 3080，重启可能换口）。桥运行时探活
# 失败本就会自动扫（port.rs 同款逻辑）；安装器探测一次让 config 直接拿到
# 真实值，设置页不再显示误导性的 3080。verify 判定：/api/settings/describe
# 响应非 404 即为 DSH 口（无鉴权时 401/400 也说明端点在）。
function Test-DshBase($base) {
    try {
        $r = Invoke-WebRequest -Uri "$base/api/settings/describe" -Method Post -Body '{}' -ContentType 'application/json' -TimeoutSec 2 -UseBasicParsing
        return ($r.StatusCode -ne 404)
    } catch {
        $resp = $_.Exception.Response
        if ($resp) { return ([int]$resp.StatusCode -ne 404) } else { return $false }
    }
}
function Find-DshBase {
    $ports = @(Get-NetTCPConnection -State Listen -ErrorAction SilentlyContinue | Where-Object {
        (Get-Process -Id $_.OwningProcess -ErrorAction SilentlyContinue).ProcessName -match 'DeepSeek'
    } | ForEach-Object { $_.LocalPort })
    Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { $_.CommandLine -match 'dsh.*bin\.js web' } | ForEach-Object {
        $ports += (Get-NetTCPConnection -OwningProcess $_.ProcessId -State Listen -ErrorAction SilentlyContinue).LocalPort
    }
    foreach ($p in ($ports | Sort-Object -Unique)) {
        $base = "http://127.0.0.1:$p"
        if (Test-DshBase $base) { return $base }
    }
    return $null
}
$DshBase = if (Test-DshBase 'http://127.0.0.1:3080') { 'http://127.0.0.1:3080' } else { Find-DshBase }
if ($DshBase) {
    Write-Ok "DSH 基址：$DshBase（已验证在听）"
} else {
    Write-Info 'DSH 基址未探得（DSH 可能未运行）——config 写默认 3080，桥启动探活失败会自动扫描'
}

# ── 2. SnowLuma（官方发行包原样下载安装）──────────────────────────────────────
Write-Step 2 'SnowLuma'
# SnowLuma 判定标志 = 发行包根的 index.mjs。三段式发现：
# ①参数/环境变量指定 ②常见位置扫描 ③交互询问；都没有才走下载。
function Test-SnowLuma($dir) {
    (Test-Path $dir) -and (Test-Path (Join-Path $dir 'index.mjs'))
}
# 官方 Releases 的 latest 元数据：上游应答时返回 release 对象；不可达/出错返回
# $null，并把 HTTP 状态写进 $script:SnowLumaChannelStatus（没拿到响应 = 0）——
# 404（上游转私）与网络故障分开提示，别把 GitHub 的 404 原文甩给用户。
function Get-SnowLumaRelease($ApiUrl) {
    $script:SnowLumaChannelStatus = 0
    try {
        return Invoke-RestMethod $ApiUrl -TimeoutSec 15
    } catch {
        $resp = $_.Exception.Response
        if ($resp) { $script:SnowLumaChannelStatus = [int]$resp.StatusCode }
        return $null
    }
}
if (-not $SnowLumaHome -or -not (Test-SnowLuma $SnowLumaHome)) {
    if ($SnowLumaHome) { Write-Info "指定位置未找到 SnowLuma（$SnowLumaHome），进入扫描…" }
    $candidates = @(
        "$env:USERPROFILE\SnowLuma"
        "$env:LOCALAPPDATA\SnowLuma"
        "$env:LOCALAPPDATA\Programs\SnowLuma"
        'D:\SnowLuma', 'D:\Tools\SnowLuma', 'C:\SnowLuma'
    )
    # 从 config.json 里找用户已配置的 homeDir（安装过 Node 版桥或设置过的）。
    # 注意 $InstallDir 此时可能还是空串（交互询问在第 4 步）——空基目录跳过。
    $bases = @($InstallDir, "$env:LOCALAPPDATA\QueQiao", (Join-Path $RepoRoot 'dist')) | Where-Object { $_ }
    foreach ($base in $bases) {
        $cfgFile = Join-Path $base 'config.json'
        if (Test-Path $cfgFile) {
            try {
                $j = Get-Content $cfgFile -Raw -Encoding UTF8 | ConvertFrom-Json
                if ($j.snowluma -and $j.snowluma.homeDir) { $candidates = @($j.snowluma.homeDir) + $candidates }
            } catch { }
        }
    }
    $found = $candidates | Where-Object { Test-Snowluma $_ } | Select-Object -First 1
    if (-not $SnowLumaHome -and $found) { $SnowLumaHome = $found }
    if ($found) {
        Write-Ok "已检测到 SnowLuma：$found"
    } elseif (-not $SnowLumaHome -or -not (Test-Path $SnowLumaHome)) {
        # 未装或装在未知位置：先问，避免给已装用户重复下载 40MB。
        Write-Info '未在常见位置找到 SnowLuma（扫描了用户目录/本地程序目录/常见盘符根，'
        Write-Info '以及 config.json 里的 snowluma.homeDir）。'
        Write-Info 'SnowLuma 上游仓库已转为非公开（2026-11 起），官方渠道多半下载不到，发行包需自备。'
        $answer = Read-Host '  已有发行包请输入其目录（发行包根，含 index.mjs）；直接回车 = 尝试从官方渠道下载'
        $trimmed = if ($null -ne $answer) { "$answer".Trim() } else { '' }
        if ($trimmed -and (Test-Snowluma $trimmed)) {
            $SnowLumaHome = $trimmed
            Write-Ok "使用指定目录：$SnowLumaHome"
        } elseif ($trimmed) {
            throw "指定目录未找到 index.mjs（$trimmed）——请确认是发行包解压根目录"
        } else {
            # 全新下载：装进用户选择的安装目录（与鹊桥同处；未选目录时回落用户目录）。
            $SnowLumaHome = if ($InstallDir) { Join-Path $InstallDir 'SnowLuma' } else { "$env:USERPROFILE\SnowLuma" }
        }
    }
}
$slExe = Join-Path $SnowLumaHome 'index.mjs'
if (-not (Test-Snowluma $SnowLumaHome)) {
    Write-Info "未检测到 SnowLuma（$SnowLumaHome）。尝试从官方 GitHub Releases 获取 win-x64 发行包…"
    $rel = Get-SnowLumaRelease 'https://api.github.com/repos/SnowLuma/SnowLuma/releases/latest'
    if (-not $rel) {
        # 渠道不可达（上游转私后的常态）：鹊桥不镜像、不分发发行包（授权边界），
        # 只能请用户自备——给一次改指本地目录的机会，再不行就明确终止。
        Write-Host ''
        if ($script:SnowLumaChannelStatus -eq 404) {
            Write-Info '官方渠道不可达：SnowLuma 上游仓库已转为非公开（2026-11 起），Release 对外 404。'
            Write-Info '发行包需自备——上游目前没有公开的获取渠道；拿到后重跑本脚本并输入其目录。'
        } else {
            Write-Info "官方渠道不可达（HTTP 状态 $($script:SnowLumaChannelStatus)，0 = 连接失败或超时）——网络不通或 GitHub 故障时可稍后重跑。"
        }
        Write-Info '鹊桥不镜像、不分发 SnowLuma 发行包（授权边界），无法代为下载。'
        Write-Info '已通过其他途径拿到发行包的话，请在下面输入它的目录（发行包根，含 index.mjs）。'
        $answer = Read-Host '  发行包目录（直接回车 = 放弃，安装无法继续）'
        $trimmed = if ($null -ne $answer) { "$answer".Trim() } else { '' }
        if ($trimmed -and (Test-Snowluma $trimmed)) {
            $SnowLumaHome = $trimmed
            Write-Ok "使用指定目录：$SnowLumaHome"
        } else {
            throw 'SnowLuma 发行包本地未找到、官方渠道也不可用——安装无法继续。'
        }
    }
}
if (Test-Snowluma $SnowLumaHome) {
    # 已装（含渠道不可达后改指的本地目录）：跳过下载。
} else {
    $asset = $rel.assets | Where-Object { $_.name -match 'win-x64(?<!lite)\.zip$' -or ($_.name -match 'win-x64' -and $_.name -notmatch 'lite') } | Select-Object -First 1
    if (-not $asset) { throw "官方 Releases 未找到 win-x64 资产（tag $($rel.tag_name)）——请手工安装后重跑" }
    Write-Info "下载 $($asset.name)（$([math]::Round($asset.size/1MB))MB，原样不修改）…"
    $zip = Join-Path $env:TEMP $asset.name
    # 进度条下载：content-length 已知（GitHub 资产带 size），按已收字节刷新
    # 百分比与进度条；30MB 以下过快时刷新节流（100ms）防闪烁。
    $req = [System.Net.HttpWebRequest]::Create($asset.browser_download_url)
    $req.AllowAutoRedirect = $true
    $req.UserAgent = 'queqiao-installer'
    $resp = $req.GetResponse()
    $total = if ($resp.ContentLength -gt 0) { $resp.ContentLength } else { $asset.size }
    $stream = $resp.GetResponseStream()
    $fs = [System.IO.File]::Create($zip)
    $buffer = New-Object byte[] 262144
    $done = 0L
    $lastTick = [DateTime]::MinValue
    try {
        while (($read = $stream.Read($buffer, 0, $buffer.Length)) -gt 0) {
            $fs.Write($buffer, 0, $read)
            $done += $read
            $now = [DateTime]::UtcNow
            if (($now - $lastTick).TotalMilliseconds -ge 100 -or $done -eq $total) {
                $lastTick = $now
                $pct = [math]::Min(100, [math]::Floor($done * 100 / $total))
                $barW = 36
                $filled = [math]::Floor($barW * $pct / 100)
                $bar = ('#' * $filled) + ('-' * ($barW - $filled))
                Write-Progress -Activity "下载 $($asset.name)" -Status "$pct%（$([math]::Round($done/1MB,1))/$([math]::Round($total/1MB,1)) MB）" -PercentComplete $pct
                Write-Host -NoNewline ("`r  [{0}] {1,3}%" -f $bar, $pct)
            }
        }
    } finally {
        $fs.Close(); $stream.Close(); $resp.Close()
    }
    Write-Host '' 
    Write-Progress -Activity "下载 $($asset.name)" -Completed
    New-Item -ItemType Directory -Force -Path $SnowLumaHome | Out-Null
    Expand-Archive $zip $SnowLumaHome -Force
    Remove-Item $zip
    Write-Ok "已安装到 $SnowLumaHome（$($rel.tag_name)）"
    Write-Info '接下来请启动 SnowLuma：登录目标 QQ → 设置里开启 OneBot 服务；'
    Write-Info '完成后 config/onebot_<QQ号>.json 会出现（queqiao 靠它自动发现 token）。'
    Read-Host '  按$回车继续（可稍后完成，config.json 的 snowluma.homeDir 将指向此路径）'
}

# ── 3. preset 部署 ────────────────────────────────────────────────────────────
Write-Step 3 'DSH preset（qq-chat / qq-chat-v2）'
$presetDst = Join-Path $DshHome 'agent-presets'
New-Item -ItemType Directory -Force -Path $presetDst | Out-Null
foreach ($p in 'qq-chat', 'qq-chat-v2') {
    Copy-Item (Join-Path $RepoRoot "dsh\agent-presets\$p") $presetDst -Recurse -Force
    Write-Ok "$p → $presetDst\$p"
}

# ── 4. 部署 queqiao（发布包直接复制；源码布局才本地构建）────────────────────
Write-Step 4 '部署 queqiao'
$Dist = $InstallDir
New-Item -ItemType Directory -Force -Path $Dist | Out-Null
# 发布包布局（Release zip）：脚本同目录自带构建好的 exe——直接复制，无需 Rust。
# 源码布局（git clone）：本地构建（要求 Rust 工具链）。
$shipped = @('queqiao.exe', 'queqiao-mcp.exe', 'queqiao-app.exe') |
    Where-Object { Test-Path (Join-Path $RepoRoot $_) }
if ($shipped.Count -ge 2) {
    Write-Ok "发布包自带可执行文件（$($shipped.Count) 个）——直接部署，无需 Rust 工具链"
    foreach ($exe in $shipped) { Copy-Item (Join-Path $RepoRoot $exe) $Dist -Force }
} else {
    Write-Info '源码安装：本地构建 release（需 Rust 工具链）…'
    Push-Location $RepoRoot
    cargo build --release
    if ($LASTEXITCODE -ne 0) { Pop-Location; throw '构建失败' }
    Pop-Location
    Copy-Item (Join-Path $RepoRoot 'target\release\queqiao.exe') $Dist -Force
    Copy-Item (Join-Path $RepoRoot 'target\release\queqiao-mcp.exe') $Dist -Force
    Copy-Item (Join-Path $RepoRoot 'target\release\queqiao-app.exe') $Dist -Force
}
$notice = Join-Path $RepoRoot 'THIRD_PARTY_NOTICES.md'
if (Test-Path $notice) { Copy-Item $notice $Dist -Force }
if ($NodeBridge -and (Test-Path $NodeBridge)) {
    if (-not (Test-Path (Join-Path $Dist 'config.json'))) {
        Copy-Item (Join-Path $NodeBridge 'config.json') $Dist
        Write-Ok '已从 Node 版桥迁移 config.json'
    }
    if (-not (Test-Path (Join-Path $Dist 'state'))) {
        Copy-Item (Join-Path $NodeBridge 'state') $Dist -Recurse
        Write-Ok '已从 Node 版桥迁移 state/'
    }
} else {
    Write-Info '未提供 -NodeBridge：全新安装走第 5 步交互式生成 config.json。'
}
Write-Ok "dist 布局就绪：$Dist"
# 登记安装位置（HKCU 注册表）——upgrade.ps1 自动探测的第一优先级。
try {
    New-Item -Path 'HKCU:\Software\QueQiao' -Force | Out-Null
    Set-ItemProperty -Path 'HKCU:\Software\QueQiao' -Name InstallDir -Value $Dist
} catch { Write-Info '安装位置登记失败（不影响安装；升级脚本会走快捷方式/进程探测）' }

# ── 5. 交互式生成最小 config.json ─────────────────────────────────────────────
Write-Step 5 'config.json'
$cfgPath = Join-Path $Dist 'config.json'
if (Test-Path $cfgPath) {
    Write-Ok "已存在 $cfgPath（跳过生成）"
    # 已有 config 的两处自愈（文本级精准插入/替换——PS 的 JSON 往返会重排
    # 并深度截断 200 键配置）：① homeDir 空白补填检测到的 SnowLuma 位置；
    # ② dsh.baseUrl 探活失败且探测到可用基址时替换。
    $raw = Get-Content $cfgPath -Raw -Encoding UTF8
    $changed = $false
    if ($SnowLumaHome -and (Test-Snowluma $SnowLumaHome)) {
        $dirJson = ConvertTo-Json $SnowLumaHome   # 带引号转义的字符串字面量
        if ($raw -match '"homeDir"\s*:\s*("")') {
            $raw = $raw -replace '"homeDir"\s*:\s*""', ('"homeDir": ' + $dirJson)
            $changed = $true
            Write-Ok "snowluma.homeDir 原为空，已补填：$SnowLumaHome"
        } elseif ($raw -notmatch '"snowluma"' -and $raw -notmatch '"homeDir"') {
            $raw = [regex]::Replace($raw, '\{', '{' + "`n  `"snowluma`": { `"homeDir`": $dirJson },", 1)
            $changed = $true
            Write-Ok "config 缺 snowluma 段，已补填 homeDir：$SnowLumaHome"
        }
    }
    if ($DshBase) {
        $m = [regex]::Match($raw, '"baseUrl"\s*:\s*"([^"]*)"')
        if ($m.Success -and $m.Groups[1].Value -ne $DshBase -and -not (Test-DshBase $m.Groups[1].Value)) {
            $raw = [regex]::Replace($raw, '"baseUrl"\s*:\s*"[^"]*"', ('"baseUrl": ' + (ConvertTo-Json $DshBase)), 1)
            $changed = $true
            Write-Ok "dsh.baseUrl（$($m.Groups[1].Value)）探活失败，已自愈为 $DshBase"
        }
    }
    if ($changed) { [IO.File]::WriteAllText($cfgPath, $raw) }
} else {
    $owner = Read-Host '  管理员 QQ 号（ownerQQ，AI 回应管理指令的对象）'
    $groups = Read-Host '  允许 AI 参与的群号（逗号分隔，可留空）'
    $privates = Read-Host '  允许 AI 私聊的 QQ 号（逗号分隔，可留空）'
    $cfg = [ordered]@{
        dsh = @{ baseUrl = $(if ($DshBase) { $DshBase } else { 'http://127.0.0.1:3080' }); model = '' }
        snowluma = @{ homeDir = $SnowLumaHome }
        ownerQQ = if ($owner) { [int64]$owner } else { $null }
        allow = @{
            groups = @($groups -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ } | ForEach-Object { [int64]$_ })
            private = @($privates -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ } | ForEach-Object { [int64]$_ })
        }
    }
    [IO.File]::WriteAllText($cfgPath, ($cfg | ConvertTo-Json -Depth 5), $Utf8NoBom)
    Write-Ok "已生成 $cfgPath（其余配置按默认值深度合并——按需参考仓库 README 修订）"
}


# MCP 注册（web + desktop 两档都写——DSH 桌面版读 desktop、CLI 读 web，
# 漏写 desktop 时 AI 会话挂不到 queqiao-mcp，2026-10-25 真机总根因）。
# 幂等三步：清 queqiao/qq-bridge 托管块 → 清无标记的 Node 版旧注册
# （snowluma 两块 + web-search-safe——后者 v0.4.19 起由本脚本托管，
# 指向 qq-bridge 仓库的旧条目一并回收）→ 追加新托管块。
function Write-McpPatch {
    param($DshHome, $ProfileName, $McpExe, $NodeExe, $SearchJs)
    $dir = Join-Path $DshHome "profiles\$ProfileName"
    $PatchFile = Join-Path $dir 'cordis.patch.yml'
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    if (-not (Test-Path $PatchFile)) { New-Item -ItemType File -Path $PatchFile -Force | Out-Null }
    $searchBlock = ''
    if ($NodeExe -and $SearchJs -and (Test-Path $SearchJs)) {
        $searchBlock = @"
    - id: mcp-web-search-safe
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: web-search-safe
        transport: stdio
        command: '$NodeExe'
        args:
          - '$SearchJs'
"@
    }
    $block = @"
# === queqiao MCP BEGIN ===
# 由 install.ps1 / scripts/upgrade.ps1 维护。
- insert:
    - id: mcp-snowluma
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: snowluma
        transport: stdio
        command: '$McpExe'
        args: []
        toolCallTimeoutMs: 725000
$searchBlock
# === queqiao MCP END ===
"@
    $existing = if ((Get-Item $PatchFile).Length -gt 0) { (Get-Content $PatchFile -Raw -Encoding UTF8).TrimStart([char]0xFEFF) } else { '' }
    $existing = $existing -replace '(?s)# === (qq-bridge|queqiao) MCP BEGIN ===.*?# === (qq-bridge|queqiao) MCP END ===\r?\n?', ''
    $existing = $existing -replace '(?ms)^-\s*insert:\s*\r?\n\s*-\s*id:\s*mcp-snowluma(-host)?\s*\r?\n.*?(?=^\S|\z)', ''
    $existing = $existing -replace '(?ms)^-\s*insert:\s*\r?\n\s*-\s*id:\s*mcp-web-search-safe\s*\r?\n.*?(?=^\S|\z)', ''
    if ($existing.Trim()) {
        [IO.File]::WriteAllText($PatchFile, ($existing.TrimEnd() + "`n`n" + $block), $Utf8NoBom)
    } else {
        [IO.File]::WriteAllText($PatchFile, $block, $Utf8NoBom)
    }
    $searchNote = if ($searchBlock) { '+web-search-safe' } else { '' }
    Write-Ok "profiles\$ProfileName\cordis.patch.yml 已注册 queqiao-mcp$searchNote（清 Node 旧块，保留其余条目）"
}
# web-search-safe 脚本先就位（注册在下面一步，Test-Path 防空注册的前提）。
$mcpSrc = Join-Path $RepoRoot 'mcp'
if (Test-Path $mcpSrc) {
    New-Item -ItemType Directory -Force -Path (Join-Path $Dist 'mcp') | Out-Null
    Copy-Item $mcpSrc (Join-Path $Dist 'mcp\') -Recurse -Force
}
# $McpExe 此前从未赋值——空串注册成 command: ''（AI 会话挂不到 qq 工具，
# 2026-10-31 真机排查实锤，upgrade.ps1 同款已修）。部署已完成，这里补上。
$McpExe = Join-Path $Dist 'queqiao-mcp.exe'
if (-not (Test-Path $McpExe)) { throw "queqiao-mcp.exe 不存在：$McpExe（refusing 写空注册）" }
# web-search-safe（联网搜索，零依赖 Node 脚本随包分发）：node 不可用只跳过
# 该条目不阻塞安装——装好 Node.js 后重跑脚本即可补上。
$NodeExe = (Get-Command node -ErrorAction SilentlyContinue).Source
$SearchJs = Join-Path $Dist 'mcp\web-search-safe\server.js'
if (-not $NodeExe) {
    Write-Info '未找到 node——web-search-safe（联网搜索）本次不注册；装好 Node.js 后重跑本脚本可补上'
}
Write-McpPatch $DshHome 'web' $McpExe $NodeExe $SearchJs
Write-McpPatch $DshHome 'desktop' $McpExe $NodeExe $SearchJs

# ── 7. 收尾：安装器与配套文件迁入安装目录（升级/重装无需回下载目录）────────
foreach ($f in @('install.bat', 'install.ps1', 'upgrade.bat', 'migrate-from-node.ps1')) {
    $srcF = Join-Path $RepoRoot $f
    if (Test-Path $srcF) { Copy-Item $srcF $Dist -Force }
}
$upgradeSrc = Join-Path $RepoRoot 'scripts\upgrade.ps1'
if (Test-Path $upgradeSrc) {
    New-Item -ItemType Directory -Force -Path (Join-Path $Dist 'scripts') | Out-Null
    Copy-Item $upgradeSrc (Join-Path $Dist 'scripts\') -Force
}
$presetSrc = Join-Path $RepoRoot 'dsh\agent-presets'
if (Test-Path $presetSrc) {
    New-Item -ItemType Directory -Force -Path (Join-Path $Dist 'dsh') | Out-Null
    Copy-Item $presetSrc (Join-Path $Dist 'dsh\') -Recurse -Force
}
Write-Ok '安装器与配套文件已迁入安装目录（升级直接在安装目录跑 upgrade.bat）'

# 桌面快捷方式。
try {
    $desktop = [Environment]::GetFolderPath('Desktop')
    $ws = New-Object -ComObject WScript.Shell
    $sc = $ws.CreateShortcut((Join-Path $desktop '鹊桥 QueQiao.lnk'))
    $appExe = Join-Path $Dist 'queqiao-app.exe'
    $sc.TargetPath = if (Test-Path $appExe) { $appExe } else { Join-Path $Dist 'queqiao.exe' }
    $sc.WorkingDirectory = $Dist
    $sc.IconLocation = $sc.TargetPath
    $sc.Save()
    Write-Ok '桌面快捷方式已创建：鹊桥 QueQiao.lnk'
} catch { Write-Info '快捷方式创建失败（不影响使用，可手动创建）。' }

Write-Host @"

安装完成。
若从 Node 版桥（qq-bridge）迁移：在安装目录运行 migrate-from-node.ps1
  powershell -NoProfile -ExecutionPolicy Bypass -File migrate-from-node.ps1 -NodeBridge <Node版桥路径>
  （一次性带走 config/会话映射/唤醒状态/日记/表情包/黑话/花费/人格卡）。

启动步骤：
  1. 确认 SnowLuma 已登录 QQ 且开启 OneBot 服务
  2. 重启 DSH（preset 与 MCP 注册生效）
  3. 在白名单群/私聊发消息，观察窗口日志与 AI 回复

"@ -ForegroundColor Green
$launch = Read-Host '是否立即启动鹊桥？（回车 = 启动，输入 n = 稍后手动启动）'
$launchAns = if ($null -ne $launch) { "$launch".Trim().ToLower() } else { '' }
if ($launchAns -ne 'n') {
    $appExe = Join-Path $Dist 'queqiao-app.exe'
    $entry = if (Test-Path $appExe) { $appExe } else { Join-Path $Dist 'queqiao.exe' }
    Write-Ok "启动 $entry"
    Start-Process $entry -WorkingDirectory $Dist
}
