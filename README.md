# openconsole-rs

**[English](#english) · [中文](#中文)**

## English

`openconsole-rs` brings the native [Windows Terminal console engine](https://github.com/microsoft/terminal/releases/tag/v1.25.2733.0) to Rust. Its `openconsole-rs-core` library powers both the standard headless `OpenConsole.exe` distributed here and [ReConsole](https://github.com/rede97/ReConsole)'s persistent Windows terminal host. You can use the same library to build your own host. Each host process manages **one Windows console**, including the shell and its child processes.

| Goal | Use |
| --- | --- |
| Run a shell or console application under ConPTY | Pair `OpenConsole.exe` with a matching `conpty.dll`. The host handles inherited handles, VT input/output, signals, resizing and shutdown. Your application draws the terminal. |
| Keep a shell running across editor restarts | Use the [ReConsole SDK and its Windows host](https://github.com/rede97/ReConsole). That host uses the core's `run_persistent()` entry point and adds authenticated reattachment over named pipes. |
| Build a custom Rust host | Start with the [capture example](crates/openconsole-core/examples/capture.rs) to read the native screen without parsing VT output. The [core library](crates/openconsole-core/src/lib.rs) also supports input, resizing, display updates and history callbacks. |
| Build a graphical host | See [ConView's `openconsole-cpui`](https://github.com/rede97/conview/tree/main/openconsole-cpui). In local mode, `run_local()` puts the console and the [CPUI](https://github.com/DEEIX-AI/cpui) window in one process. CPUI draws cells, styles and the cursor directly from the native screen. |

Both projects use the filename `OpenConsole.exe`. Choose the ConPTY build from this project for `conpty.dll`, or the persistent build from ReConsole for its SDK.

### Why separate the core from the host?

Windows already maintains the screen, cursor and active buffer for a console. ReConsole reads that state directly from the core when a client reconnects. A middle process doesn't have to parse VT output continuously to keep a second screen in sync. Close the last window and its rendering caches can go away while the shell keeps running. With many long-lived sessions, that leaves more memory for the agents doing the work.

### Deploy with ConPTY

1. Choose the [x64 or ARM64 release](https://github.com/rede97/openconsole-rs/releases) for your application and verify the ZIP against its `.sha256` file. The ZIP contains only `OpenConsole.exe` and the [Microsoft Terminal license](LICENSE-Microsoft-Terminal). The executable is built by this project, not signed by Microsoft. The historical [v0.1.0 bundle](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0) predates this layout.
2. Obtain `runtimes/win-x64/native/conpty.dll` or `runtimes/win-arm64/native/conpty.dll` from the [matching Microsoft package](https://github.com/microsoft/terminal/releases/download/v1.25.2733.0/Microsoft.Windows.Console.ConPTY.1.25.260930003.nupkg). Place it beside `OpenConsole.exe` in a trusted application directory. **Never replace Windows system files.**
3. Load that DLL explicitly and use its ConPTY API. A successful call to the system `CreatePseudoConsole` alone does not prove that your copy of the host ran.

## 中文

`openconsole-rs` 让 Rust 应用直接使用 [Windows Terminal 的原生控制台引擎](https://github.com/microsoft/terminal/releases/tag/v1.25.2733.0)。核心库 `openconsole-rs-core` 既是本项目标准无头宿主的基础，也是 [ReConsole](https://github.com/rede97/ReConsole) 在 Windows 上实现持久化会话的基础。其他项目也可以用它开发自己的控制台宿主。**一个宿主进程管理一个 Windows 控制台**，其中可以运行 Shell 和它的子进程。

- **接入 ConPTY**：将本项目发布的 `OpenConsole.exe` 与匹配的 `conpty.dll` 配套使用。宿主处理 VT 输入输出、信号、尺寸调整与关闭，应用负责绘制界面。
- **让编辑器重启后接回原来的 Shell**：使用 [ReConsole SDK 和配套的 Windows 宿主](https://github.com/rede97/ReConsole)。该宿主通过核心库的 `run_persistent()` 保持控制台运行，并通过命名管道实现身份验证和重新接入。
- **二次开发**：从[读屏示例](crates/openconsole-core/examples/capture.rs)开始，直接读取原生屏幕，无需反向解析 VT 输出。[核心库](crates/openconsole-core/src/lib.rs)还提供输入、网格调整、显示更新和历史回调。详见[如何选择宿主入口](docs/architecture.md)。
- **开发图形宿主**：参考 [ConView 的 `openconsole-cpui`](https://github.com/rede97/conview/tree/main/openconsole-cpui)。本地模式通过 `run_local()` 在同一进程中运行控制台和 [CPUI](https://github.com/DEEIX-AI/cpui) 窗口，直接读取原生单元格、样式和光标进行绘制。

两个项目的宿主都叫 `OpenConsole.exe`。使用 `conpty.dll` 时从本项目下载标准版；使用 ReConsole SDK 时从 ReConsole 下载持久版。

### 为什么把控制台内核与宿主分开？

**下一代终端应该把更多内存留给 Agent。** Windows 控制台本来就维护着字符网格、光标和主备屏。把这套能力开放给宿主后，ReConsole 在客户端重连时可以直接读取原生屏幕，不必再让中间进程持续解析 VT 输出、同步维护第二份屏幕。

即使十个 Agent 同时在后台工作，也只有正在查看的会话需要绘制界面。关闭最后一个窗口，前端的字形缓存和渲染缓冲就可以释放，Agent 仍在原来的控制台里运行。

### 部署到应用目录

1. 按应用架构下载 [x64 或 ARM64 发行包](https://github.com/rede97/openconsole-rs/releases)，用 `.sha256` 校验 ZIP。压缩包仅含项目构建的 `OpenConsole.exe` 和[微软许可](LICENSE-Microsoft-Terminal)，程序没有微软签名。旧版 [v0.1.0](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0) 是拆分前的组合包。
2. 从[匹配的微软包](https://github.com/microsoft/terminal/releases/download/v1.25.2733.0/Microsoft.Windows.Console.ConPTY.1.25.260930003.nupkg) 中取出 `runtimes/win-x64/native/conpty.dll` 或 `runtimes/win-arm64/native/conpty.dll`，与 `OpenConsole.exe` 放在同一个可信应用目录。**不要替换 Windows 系统文件。**
3. 显式加载该 DLL 并使用它导出的 ConPTY API。仅调用系统的 `CreatePseudoConsole` 成功，不能证明启动的是这个宿主。

## Build and verify / 构建与验证

Use a Git clone, stable Rust (MSVC), Visual Studio C++ tools for x64 or ARM64 and Windows SDK 10.0.26100.0. Run from the repository root. The build checks the [pinned upstream version](terminal.version) and writes `target\release\OpenConsole.exe`.

请使用 Git 克隆仓库，安装稳定版 Rust（MSVC）、对应架构的 Visual Studio C++ 工具和 Windows SDK 10.0.26100.0。在仓库根目录执行以下命令，构建会校验[上游版本](terminal.version)，生成 `target\release\OpenConsole.exe`。

```cmd
git submodule update --init terminal
cargo build --release --locked
cargo run --release --locked --example capture -- --capture -- cmd.exe /d /q
```

For a separate Rust host, `bash tools/export-core.sh` exports a local binary SDK to `target/core-sdk`. Pass its generated `core.toml` to `cargo --config <absolute-path-to-core.toml> build --release` in the consuming project. It supplies `openconsole_rs_core`, the native library search path and `OPENCONSOLE_CORE_SDK` for the manifest and resource. Use the same rustc, target architecture and MSVC tools. Re-export after a compiler change or moving the directory; this is not a stable ABI or a public SDK download.

自定义 Rust 宿主可在此目录通过 Git Bash 执行 `bash tools/export-core.sh`，在消费工程使用 `cargo --config <core.toml 的绝对路径> build --release`。工作流中的 `core-sdk-x64` / `core-sdk-arm64` 是构建中间产物，不加入标准发行包。移动 SDK 目录后在其中运行 `bash configure-core.sh` 重新生成本机配置；更换编译器、架构或 MSVC 工具链后重新导出。

From Git Bash, run `bash tools/package.sh x64` or `bash tools/package.sh arm64` with the matching native toolchain. This checks the Microsoft package and DLL hashes, verifies the DLL signature, and probes the actual host before packaging. The DLL is a test fixture only.

用对应架构的原生工具链，在 Git Bash 中执行 `bash tools/package.sh x64` 或 `bash tools/package.sh arm64`。脚本在打包前核对微软包及 DLL 的哈希、验证 DLL 签名，并通过真实 ConPTY 验证宿主。DLL 只用于验证，不随包发布。
