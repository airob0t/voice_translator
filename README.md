# 星译 xingyi_client

Tauri 2 + Svelte 桌面端实时语音翻译客户端。采集麦克风 / 系统音频，通过 WebSocket 直连 Qwen / 豆包官方实时翻译服务，实时返回源文、译文与合成音频，无需星译账号或业务后端。

> 这是一个 Rust workspace（`crates/*` + `src-tauri`）加 Svelte 前端（`ui/`）的项目。早期版本是 Go 实现，现已全部迁移到 Rust/Tauri —— 历史 Go 命令（`go run . --target=...`）已不再适用。

## 架构

```
麦克风/系统音频 ──采集/重采样──▶ src-tauri (会话编排)
                                     │   TranslatorClient (crates/core)
                                     ├── crates/qwen    (JSON 事件)
                                     │      │  WebSocket + Bearer API Key
                                     │      ▼
                                     │      Qwen 官方实时翻译服务
                                     │
                                     └── crates/doubao  (Protobuf 帧)
                                            │  WebSocket + App ID / App Key
                                            ▼
                                            豆包官方实时语音翻译服务
```

主要 crate：

| crate | 职责 |
|---|---|
| `crates/core` | `TranslatorClient` trait、配置与事件类型 |
| `crates/doubao` / `crates/qwen` | 两个官方翻译服务的 WebSocket 客户端 |
| `crates/audio` | 音频采集、重采样、PCM 处理（cpal / CoreAudio）|
| `crates/macos-shm` | macOS 共享内存虚拟音频设备 |
| `crates/windows-native` | Windows 原生音频端点枚举 / 默认设备切换（COM）|
| `crates/privacy` | 日志脱敏（会话 ID / 连接 ID / 模型名）|
| `crates/protogen` | Protobuf 代码生成 |
| `src-tauri` | Tauri 应用：IPC、本地服务配置、会话生命周期 |

## 译音播放约定

现行约定（2026-09-11，用户确认）：译音按原始时长和顺序排队播放，1.2 秒的译音应播放 1.2 秒。允许正常排队及相应等待延迟，不因积压自动加速、压缩或丢弃译音。完整要求见 [译音排队播放约定](docs/audio-playback-policy.md)；平台实现与验证状态另见音频修复记录。

## 环境要求

- Rust stable（仓库 `rust-toolchain.toml` 已固定 channel + clippy/rustfmt）
- Node 20+ 与 pnpm 10+
- Tauri CLI：`cargo install tauri-cli --version "^2"`（提供 `cargo tauri` 命令；Windows 打包脚本则使用 `ui/node_modules` 中的 `@tauri-apps/cli`）

Protobuf 代码已随仓库生成好；如需重新生成参考 [`protos/HOWTO.md`](protos/HOWTO.md)（`crates/protogen` 通过 `protoc-bin-vendored` 自带 protoc，通常无需系统安装）。

## 开发运行

```bash
# 安装前端依赖（首次）
pnpm --dir ui install

# 启动开发模式（自动拉起 Vite dev server + Tauri 窗口）
cargo tauri dev
```

## 构建打包

现行 macOS 打包约定（2026-09-17 核对）：驱动独立构建后，将完整的新版驱动包拷贝到 `driver/translatorAudio.driver`。`build_macos_pkg.sh` 使用该预编译包，不负责构建驱动；安装时检查并更新已有驱动，直接替换、不备份旧驱动。新版客户端须搭配 v5 驱动（1.0.3 / 构建号 3），详见 [虚拟麦克风重接修复](docs/2026-09-17-macos-receiver-reconnect.md)。Windows 继续使用原有 VB-CABLE 路径。


```bash
# macOS：构建 .app 并打成 .pkg（自动构建前端、读取 workspace 版本号）
bash scripts/build_macos_pkg.sh

# Windows（PowerShell）：构建并生成 NSIS 安装包
pwsh scripts/build_windows.ps1
```

## 测试

```bash
# 全量单元 / 契约测试
cargo test --workspace

# 单个 crate
cargo test -p xingyi-app
cargo test -p xingyi-qwen

# 静态检查
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

CI 见 [`.github/workflows/automated-tests.yml`](.github/workflows/automated-tests.yml)：当前纳入提交范围的配置使用 `macos-14`，在 push / PR 时构建前端，运行工作区测试、版本同步检查、Clippy 和格式检查。Windows 矩阵与驱动升级检查尚未纳入本次改动，不计入已有 CI 覆盖。

## 官方服务配置

客户端无需星译账号或自建后端。在应用界面的“官方服务配置”中填写并保存以下信息，配置保存在本机 `settings.json`：

- **模型一 Qwen（默认）**：填写阿里云百炼 API Key；模型名默认为 `qwen3.8-livetranslate-flash-realtime`，可按实际开通情况修改。客户端直连 `wss://dashscope.aliyuncs.com/api-ws/v1/realtime`。
- **模型二 豆包**：填写火山引擎 App ID（共用配置项 `app_id`）和豆包 App Key。Resource ID 固定为 `volc.service_type.10053`，无需填写。客户端直连 `wss://openspeech.bytedance.com/api/v4/ast/v2/translate`。

启动翻译前需先保存当前所选模型的必填配置。密钥仅用于对应官方服务的连接鉴权，不要提交到代码仓库或写入日志。

“本地客户端”指不经过星译业务后端；音频翻译仍依赖所选官方云端服务，需要保持网络连接并确保账号已开通相应服务。

## 系统音频翻译（可选）

“翻译系统声音”模式需要一个虚拟音频设备把系统输出回采为输入：

- macOS：安装并选择 **星译** 虚拟音频设备（共享内存驱动）。新驱动随软件配套分发；固定共享内存路径为 `/translatoraudio_input_shm` 和 `/translatoraudio_output_shm`，不得修改或添加版本前缀（2026-09-11，用户确认）。
- Windows：安装 VB-CABLE（见 `scripts/install-vb-cable-drivers.ps1`），应用会在开关该模式时自动切换默认输入/输出端点，并在退出时恢复。

首次使用需在系统设置中授予麦克风权限。
