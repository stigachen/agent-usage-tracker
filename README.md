# Agent Usage Tracker

macOS 菜单栏和 Windows 托盘应用，用于查看各家 coding agent 的用量余额（Copilot、Codex、Grok、Antigravity、Claude Code 等）。

技术栈：Tauri 2 + Svelte 5 + Rust

## 界面语言

在 **Settings → General → Language**（设置 → 通用 → 语言）中选择 **English**、
**简体中文**或**跟随系统**，修改后立即生效，macOS 和 Windows 使用相同的设置。
默认跟随系统的首选界面语言；简体中文（`zh-CN`、`zh-SG`、`zh-Hans`）使用中文，
其他语言（包括繁体中文）使用英文兜底。应用启动和打开面板时会重新读取系统语言。

语言偏好保存在 `config.json` 的 `language` 字段中（`system` / `en` / `zh-CN`）。
旧配置缺少该字段时默认为 `system`，账号和其他设置保持不变。
服务名称、模型名称以及未识别的服务端错误详情保留原文。

## 支持的 Provider

| Provider | 状态 |
|---|---|
| GitHub Copilot | 可用 |
| Codex | 可用（凭据来自 Codex CLI） |
| Grok | 可用 |
| Antigravity | 可用（通过官方 `agy` CLI 查询） |
| Claude Code | ⚠️ 未经实机测试（凭据来自 Claude Code，用量接口未公开，可能随时变化） |

### 刷新与隐藏账号

不同服务并发查询，同一服务内的账号依次查询。打开总览时，已隐藏且未固定在托盘的账号会沿用上次用量，
不重复查询额度。应用仍会检查本地 CLI 登录状态，避免切换账号后显示旧账号的用量。
进入服务详情、取消隐藏或将账号固定到托盘时，应用会自动补查此前跳过的账号。
启动、手动刷新和定时刷新仍查询全部账号；反复打开面板不会推迟定时刷新。

### Copilot 按模型用量（可选）

Copilot 主额度只需在应用内用 GitHub 登录。若还想看按模型的 AI credits 明细和额外用量（additional usage），需为每个账号单独提供一个 GitHub token：

1. 打开 Settings → Accounts → Copilot model usage，点 **Set up**
2. 点 **Create token on GitHub ↗**，确认浏览器当前登录的是该账号，生成一个带 `user` scope 的 classic token
3. 粘贴并保存。应用会校验 token 属于该账号且能读取账单，通过后存入系统凭据存储（macOS Keychain / Windows Credential Manager）

token 只用于读取 `GET /users/{login}/settings/billing/ai_credit/usage`；失效时只影响明细，主额度照常显示。多账号各自配置，互不影响。

### Grok CLI 凭据

Grok 用量来自 CLI 的登录凭据。macOS 默认读取 `~/.grok/auth.json`，Windows 默认读取
`%USERPROFILE%\.grok\auth.json`；两个平台都可用 `GROK_HOME` 指定另一个凭据目录。
建议使用绝对路径，该变量必须对 **Agent Usage 进程**可见；只在终端中设置变量，不会影响已启动的应用。
未设置或为空时使用默认目录；指定目录中的文件缺失或无效时，不会改读默认目录。

每次读取一个目录中的一个账号：优先选标准 Grok CLI 的 xAI 登录记录，其次选唯一的其他
`https://auth.x.ai` 客户端记录，最后兼容旧版 `https://accounts.x.ai/sign-in` 记录。
多个非标准 xAI 客户端记录并存时会报告无法确定账号；选中的凭据过期或损坏时，
不会偷偷改用其他记录。暂不解析 CLI 的自定义企业认证配置，也不支持 API key 用量或同时监控多个 Grok 目录。

一次用量查询始终使用同一份凭据，请求结束时再检查账号。账号或计费主体已切换时丢弃旧结果，
同一账号正常更新 token 时保留成功的结果。应用只读凭据，不修改文件，也不主动续期；
凭据过期后仍需运行 Grok CLI 更新。应用每 2 秒检查一次选中的凭据，连续两次检测到相同的变化后，
自动刷新 Grok；检测到变化通常需要 2–4 秒，正在进行的请求会先完成。账号隐藏时也能检测登录变化。
仅修改文件格式或其他未选中记录不会触发请求；Grok 的凭据变化不会额外刷新其他服务，也不会重置定时刷新计时。

Grok 卡片区分登录过期、登录信息读取失败、网络失败等情况。已成功读取过的用量会在同一账号刷新失败时
保留，显示为**历史用量**并标注上次成功更新时间；历史数值不会参与菜单栏 / 托盘的剩余额度计算，
包括固定选择 Grok 账号的情况。历史数据仅存于内存，退出应用后清除；账号、计费主体、凭据目录切换，
或无法确认当前账号时也会清除。恢复后重新显示实时用量。

### Antigravity CLI（`agy`）

Antigravity 用量通过官方 `agy` CLI（需 v1.5.22+）读取登录态和额度（`agy login --status` 与 `agy usage --json`），
包含 Gemini 模型组与 Claude / GPT 模型组的 5 小时及每周额度。应用只调用 CLI 查询，不直接读取或修改钥匙串凭据。

默认按环境变量 `PATH` 及官方安装路径自动查找 `agy`（macOS 如 `~/.local/bin/agy`，Windows 如 `%LOCALAPPDATA%\agy\bin\agy.exe`）；
若安装在自定义位置，可通过对 **Agent Usage 进程**可见的 `AGY_BIN` 环境变量指定可执行文件的完整路径（指定路径不存在时不会回退到默认位置）。
使用 Gemini API key 登录时无套餐额度窗口，卡片会提示该状态。

## 开发

需要 Node.js LTS、项目 `packageManager` 指定版本的 pnpm，以及 Rust stable。
系统依赖见 [Tauri 环境准备](https://v2.tauri.app/start/prerequisites/)。

```bash
pnpm install
pnpm tauri dev
```

### Windows 首版（免安装）

下载 Release 中的 `Agent.Usage_<版本>_windows_x64_portable.zip`，或 CI 的
`agent-usage-windows-x64-portable` 产物，解压后双击 **Agent Usage.exe**。
应用启动后位于系统托盘，不需要安装应用或管理员权限。

运行依赖系统的 [Microsoft Edge WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/#download-section)。
Windows 11 和大多数 Windows 10 已有该组件；缺失时需单独安装。便携包不附带或自动安装
WebView2，Visual C++ 运行库已静态链接到程序中。

目标平台为 **Windows 10/11 x64**，当前仍需 Windows 实机验收。开发时安装
Visual Studio Build Tools 的 **Desktop development with C++**（含 Windows SDK）、
Rust MSVC 工具链和 Microsoft Edge WebView2 Runtime，再执行上面的开发命令。

```powershell
pnpm check
cargo test --locked --manifest-path src-tauri/Cargo.toml
pnpm tauri build --target x86_64-pc-windows-msvc --no-bundle
./scripts/package-windows.ps1
```

便携 ZIP 输出在 `src-tauri/target/Agent.Usage_<版本>_windows_x64_portable.zip`。
`tauri.windows.conf.json` 会自动合并，关闭安装包生成。

- 左键点击托盘图标展开/收起面板，右键菜单提供打开、刷新和退出。
- Windows 的剩余额度显示在托盘悬停提示中，可在 Settings → System tray 选择账号。
- 关闭面板后继续驻留托盘；再次启动会打开已有实例。
- Copilot 在应用内登录，token 存入 Windows Credential Manager。
- Codex、Claude Code、Grok、Antigravity 使用当前 Windows 用户的本地 CLI 登录态：

  | Provider | 默认读取路径 | 可覆盖的环境变量 |
  |---|---|---|
  | Codex | `%USERPROFILE%\.codex\auth.json` | `CODEX_HOME` |
  | Claude Code | `%USERPROFILE%\.claude\.credentials.json` | `CLAUDE_CONFIG_DIR` |
  | Grok | `%USERPROFILE%\.grok\auth.json` | `GROK_HOME` |
  | Antigravity | `%LOCALAPPDATA%\agy\bin\agy.exe`（或 `PATH`） | `AGY_BIN` |

仅在 WSL 中登录的凭据不会自动发现。环境变量须对运行应用的 Windows 进程可见。
应用配置位于 `%APPDATA%\com.stigachen.agentusage\config.json`。
免安装不代表数据随程序目录移动；换电脑仍需重新登录。
更新时从托盘退出应用，再覆盖原目录中的 `.exe`。若开启 Launch at login，需保持程序路径；
移动或删除前先关闭该选项，移动后可重新开启。

PR 和 `main` 的 CI 会在 macOS / Windows 上运行检查，在 Windows 上解压并启动便携程序，
再上传 `agent-usage-windows-x64-portable` 供测试；也可手动运行 CI，无需发布版本。
首版 Windows 程序尚未配置代码签名，系统可能显示未知发布者或 SmartScreen 提示。

## 工程结构

- `src/routes/+page.svelte`：托盘面板入口、刷新事件、动态窗口高度。
- `src/lib/`：总览、Provider 卡片、设置和拖拽排序。
- `src-tauri/src/lib.rs`：Tauri 命令、后台刷新、托盘和窗口生命周期。
- `src-tauri/src/providers/`：统一 Provider 接口，以及各家的认证发现和用量请求。
- `src-tauri/src/store.rs`：非敏感配置写入 JSON，token 交给系统凭据存储。
- `.github/workflows/`：跨平台检查、Windows 便携测试包，以及正式发布流程。
- `scripts/package-windows.ps1`：将 Windows 可执行文件和使用说明打包为 ZIP。

## 发布

见 [docs/RELEASING.md](docs/RELEASING.md)。
