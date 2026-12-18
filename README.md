![Banner](banner.svg)

# LibChatBackups

[![build](https://github.com/DeepslateQAQ/LibChatBackups/actions/workflows/build.yml/badge.svg?branch=master)](https://github.com/DeepslateQAQ/LibChatBackups/actions/workflows/build.yml)
[![upstreams](https://github.com/DeepslateQAQ/LibChatBackups/actions/workflows/upstreams.yml/badge.svg?branch=master)](https://github.com/DeepslateQAQ/LibChatBackups/actions/workflows/upstreams.yml)

在 AI 聊天客户端之间搬家：解析、编辑、合并、转换和写出聊天备份。

同一套 Rust 核心提供 Python、Node.js、浏览器 WASM、C/C++ 与 C# 绑定。命令行工具 `lcb` 是一个直接使用 Node.js 公共 API 的示例应用。输入始终只读，输出经过完整校验后原子发布；目标格式装不下的内容会逐类列出，不会悄悄丢弃。

## 支持的格式

可写（原生备份）：

| 格式 ID | 读取 | 写出 | 说明 |
| --- | --- | --- | --- |
| `rikkahub` | Room 24–35 | Room 35（`--legacy` 为 Room 24） | 数据库、设置与附件；含 FTS 重建、preview 与节点选择 |
| `kelivo` | archive 2/3 + Drift 1–3、5–9、JSON1、KELIVENC v2–v4 | archive 3 + Drift 9（`--legacy` 为 chats.json v1），AES-256-GCM v3 或 ChaCha20-Poly1305 v4 | 记忆、创作库、用量、媒体用量 |
| `cuplivo` | archive 2/3/4 + Drift 1–3、5–9、JSON2、JSONL2、KELIVENC v2/v3 | archive 4 + Drift 8（`--legacy` 为 chats.json v2），仅 AES-256-GCM v3 | 群聊名册、逐条发言者、主动关怀、压缩配置 |
| `cherry-studio` | 完整、精简与旧版 v7 桌面备份 | v7 ZIP（SQLite + 资源） | 话题树、Agent 会话、文件关联与 FTS |

Kelivo v1.3.10 的原生备份和旧版 JSON 互转时，会保留每次请求的用量和子代理模型设置。
按 Cuplivo v6.1.0（预发布版）的规则，备份会移除设备本地的编辑记录和创作批次接收标记，以便在恢复后重试创作任务。

只读导入：

| 格式 ID | 说明 |
| --- | --- |
| `chatgpt` | 官方导出、分卷、附件卷与独立附件目录 |
| `deepseek` | 旧版映射树与 v3 归档（含 ZIP64）、原始 v3 会话 |
| `xai` | Grok 账号导出、项目、任务、媒体帖子与生成图链接 |
| `claude` | 个人导出、编号分卷、`data_files` 清单与项目快照 |

账号、账单、登录历史等非 AI 业务数据只计数，不写入目标。

## 获取构建产物

[构建工作流](https://github.com/DeepslateQAQ/LibChatBackups/actions/workflows/build.yml) 为 `linux-x64`、`linux-arm64`、`osx-x64`、`osx-arm64` 和 `win-x64` 构建并验证安装包。每次运行的 Artifacts 区域提供两类下载，均附 `SHA256SUMS`。

- `LibChatBackups-<版本>-<rid>` 包含 abi3 wheel、可搬移 CMake SDK、Node 插件和 FFI 库。
- `LibChatBackups-<版本>-packages` 包含覆盖五个平台的 NuGet 和 npm 包。npm 包还包含浏览器所需的 WebAssembly 资源。工作流仅上传构建产物，不向包注册表或 GitHub Releases 发布。

- 仓库：<https://github.com/DeepslateQAQ/LibChatBackups>
- 工作流运行记录：<https://github.com/DeepslateQAQ/LibChatBackups/actions/workflows/build.yml>

## 命令行

Node.js ≥ 22。首次发布到 npm 后，可以直接用 npx，或全局安装后运行：

```sh
npx @deepslateqaq/lcb --help
npx --package @deepslateqaq/lcb lcb convert backup.zip --to kelivo
npm install -g @deepslateqaq/lcb
lcb --version
```

未发布时可从上方 `-packages` 产物解压 `.tgz`，在解压目录运行 `npm install -g ./deepslateqaq-lcb-0.2.0.tgz`（按版本替换文件名）。npm 包已包含五个平台的原生模块，使用 CLI 只需要 Node.js，无需 Python 或 Rust。

```sh
lcb formats                       # 查看支持的格式和读写能力
lcb detect backup.zip             # 识别格式，无需解密
lcb view backup.zip               # 查看备份统计，不显示聊天内容
lcb convert backup.zip            # 在终端中选择目标，预览后确认
lcb convert backup.zip -t kelivo -o chat.zip
lcb help convert                  # 查看合并、加密和其他转换选项
```

终端选择器支持直接输入名称筛选、方向键或 Tab 切换、Enter 确认、Esc 取消。`--lang zh|en|auto` 设置语言，`--color auto|always|never` 和 `--no-color` 控制颜色。脚本可以使用 `--json` 获取无颜色的结构化结果；此模式不交互，转换时必须指定 `--to`。

也可以沿用源路径在前的写法：

```sh
lcb SOURCE --to <format> [-o PATH] [-f|--force] [--legacy] [--from <format>] \
    [--merge-into BASE] [--strict] [--exclude-credentials] [--allow-plaintext] \
    [--encryption aes256gcm|chacha20poly1305] \
    [--password-file P] [--base-password-file P] [--output-password-file P]
```

- `SOURCE` 可以是文件或目录；`--to` 只接受四个可写格式。
- 默认输出在源旁边：`<stem>.<format>[.legacy].zip`，加密输出使用 `.kbackup`。
- `--merge-into BASE` 只读取属于目标格式的已有备份，输出始终另存。
- 非交互调用从 UTF-8 文件读取口令，去掉末尾一个换行符。交互向导也支持隐藏输入。命令行不接受明文口令，`--force` 也不能覆盖口令文件。
- 加密源写到明文目标需要显式 `--allow-plaintext`，且不能同时要求加密输出。
- 交互终端里会展示检测结果、让你选择目标、预览全部损失并分别确认覆盖与发布（默认 No）。
- 退出码：`0` 成功（有损转换在非严格模式下仍是 0），`1` 转换失败或严格模式拒绝，`2` 参数错误，`130` 取消。

`rikkelivo` 在 0.x 系列提供同一份实现：`rikkelivo SOURCE --to kelivo`，以及隐藏的 `rikkelivo to-rikkahub` / `to-kelivo` 兼容子命令（会在 stderr 提示一次弃用）。

## 库

Rust（`lcb-codecs`）导出统一的公共入口：

```rust
use lcb_codecs::*;

let doc = parse(&input, &ParseOptions::default())?;
let plan = prepare(&doc, base.as_ref(), &WriteOptions::new("kelivo"))?;
let result = write(&plan, Output::Path { path, force: false })?;
```

`Document` 暴露 `list` / `get` / `read_asset` / `apply` 与诊断；`Plan` 固定本次投影并在严格模式下拒绝发布有损结果。

- Python：`import libchatbackups`。wheel 只提供库，不再安装命令行入口。
- Node.js ≥ 22：`@deepslateqaq/lcb`（原生模块、`lcb` 和 `rikkelivo` 命令）与 `@deepslateqaq/lcb/browser`（离线 WASM + SQLite WASM + OPFS 暂存）。
  [命令行示例](bindings/node/lib/cli.js) 演示如何用 `detect`、`parse`、`prepare` 和 `write` 处理备份。`await document.summary()` 只返回格式、加密状态和数据量，不读取消息正文或附件内容。
- C ABI / C++17：`crates/lcb-ffi` 生成 `liblcb_ffi`，`bindings/cpp` 提供可搬移的 CMake SDK（`find_package(LibChatBackups CONFIG REQUIRED)`，目标 `LibChatBackups::lcb`）。
- C#：`bindings/csharp` 产出 .NET 8 NuGet `LibChatBackups`，原生库按 RID 放在 `runtimes/<rid>/native/`。

跨 JS 边界的 64 位整数使用十进制字符串，避免浮点舍入。

## 构建

需要 Rust 1.97+、Python 3.10+（uv、maturin）、Node.js 22+、CMake、C++17 编译器和 .NET 8 SDK。

```sh
# 构建 Node.js 绑定并运行命令行工具
npm --prefix bindings/node ci
npm --prefix bindings/node run build:native
node bindings/node/cli.js --help

# Python 绑定（仓库根目录）
uv sync --locked --group dev
uv run maturin develop --release
uv run pytest -q tests bindings/python/tests

# Rust workspace
cargo test --locked --workspace
cargo test --locked -p lcb-codecs --test conformance

# 本机构建 FFI、wheel、C++ SDK 与 Node 插件到 dist/
scripts/build.sh
```

浏览器构建还需要 `wasm32-unknown-unknown` 目标和 `wasm-bindgen-cli` 0.2.130。依次运行 `npm --prefix bindings/node ci` 和 `npm --prefix bindings/node run build:web`，再用 `npm --prefix bindings/node run test:browser` 在 Chromium 中验证。

## 发布配置

在 GitHub 仓库的 Settings → Environments 创建下表的环境，部署规则仅允许标签 `v*`。在各注册表添加 GitHub Actions 可信发布者时，所有者填 `DeepslateQAQ`，仓库填 `LibChatBackups`，工作流只填 `release.yml`。环境名与下表一致。

| 渠道 | 环境 | 首次配置 |
| --- | --- | --- |
| npm | `npm` | 用有 `@deepslateqaq` 写权限的账号手动发布验过的 `.tgz`，然后在包设置绑定可信发布者，允许 `npm publish`。 |
| PyPI | `pypi` | 在账户 Publishing 页面为 `libchatbackups` 添加 Pending Publisher。 |
| NuGet | `nuget` | 新建允许发布 `LibChatBackups` 新包与新版本的策略；将个人用户名设为该 GitHub 环境的变量 `NUGET_USER`。 |
| crates.io | `crates-io` | 先本地发布 Rust 库，再为每个 crate 绑定可信发布者。CLI 随 npm 分发。 |
| GitHub Releases | `github-release` | 分发各平台的 SDK 和统一的 npm 包。使用工作流自带的 `GITHUB_TOKEN`，无需个人令牌。 |

在 Actions → Release LibChatBackups 手动运行。所有渠道默认关闭：先在 `master` 预演构建、验包和归档。正式发布选择 `master` 历史上与各包版本一致的 `vX.Y.Z` 标签，勾选尚未发布的渠道。普通推送、打标签和 PR 不会发布。

## 测试与验证

`tests/fixtures/` 与 `tests/conformance/` 保存独立的合成样本和观察预期；`tests/backup_fixtures.py` 用标准库直接建库和读取输出，不调用被测写出器。

```sh
python3 scripts/check-upstreams.py
```

上游发布检查（[upstreams.yml](https://github.com/DeepslateQAQ/LibChatBackups/actions/workflows/upstreams.yml)）每天 UTC 03:00 与手动触发；发现版本或锁定文件摘要变化时报告差异并失败，不会自动替换运行时文件。