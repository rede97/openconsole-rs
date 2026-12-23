# openconsole-rs

**[English](#english) · [中文](#中文)**

## English

`openconsole-rs-core` is the only Cargo package here. It provides a Rust library for hosting **one Windows console per process** and builds the standard headless `OpenConsole.exe` for ConPTY. The console engine is native code from [Windows Terminal v1.25.2733.0](https://github.com/microsoft/terminal/releases/tag/v1.25.2733.0), not a Rust reimplementation.

| Goal | Use |
| --- | --- |
| Run a shell or console application under ConPTY | Pair `OpenConsole.exe` with a matching `conpty.dll`. The host handles inherited handles, VT input/output, signals, resizing and shutdown. Your application draws the terminal. |
| Build a custom Rust host | Use the [core library](crates/openconsole-core/src/lib.rs) to read the active screen, send input, resize the grid or receive display updates. The [capture example](crates/openconsole-core/examples/capture.rs) reads the native screen without parsing VT output. |

The executable has no UI, reattachment endpoint, session manager or network listener. It rejects `--persistent` as the first argument with exit code `87`. There is no persistence feature, client SDK or management CLI in this repository.

### Deploy with ConPTY

1. Choose the [x64 or ARM64 release](https://github.com/rede97/openconsole-rs/releases) for your application and verify the ZIP against its `.sha256` file. The ZIP contains only `OpenConsole.exe` and the [Microsoft Terminal license](LICENSE-Microsoft-Terminal). The executable is built by this project, not signed by Microsoft. The historical [v0.1.0 bundle](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0) predates this layout.
2. Obtain `runtimes/win-x64/native/conpty.dll` or `runtimes/win-arm64/native/conpty.dll` from the [matching Microsoft package](https://github.com/microsoft/terminal/releases/download/v1.25.2733.0/Microsoft.Windows.Console.ConPTY.1.25.260930003.nupkg). Place it beside `OpenConsole.exe` in a trusted application directory. **Never replace Windows system files.**
3. Load that DLL explicitly and use its ConPTY API. A successful call to the system `CreatePseudoConsole` alone does not prove that your copy of the host ran.

## 中文

本仓库只有一个 Cargo 包 `openconsole-rs-core`：它既是 Rust 控制台运行库，也生成供 ConPTY 使用的标准无头 `OpenConsole.exe`。**一个宿主进程管理一个 Windows 控制台**，其中可以运行 Shell 和它的子进程。底层使用 [Windows Terminal v1.25.2733.0](https://github.com/microsoft/terminal/releases/tag/v1.25.2733.0) 的原生控制台引擎，并非用 Rust 重写的终端模拟器。

- **接入 ConPTY**：宿主处理继承句柄、VT 输入输出、信号、尺寸调整与关闭。终端界面由调用方绘制。宿主不提供断线重连、会话管理或网络监听。首参数为 `--persistent` 时直接返回错误码 `87`。本仓库不提供持久化功能开关、客户端 SDK 或管理命令行工具。
- **开发自定义宿主**：直接使用 [Rust 库](crates/openconsole-core/src/lib.rs) 读取活动屏幕、输入、调整字符网格或接收显示更新。[读屏示例](crates/openconsole-core/examples/capture.rs) 不用自行解析 VT 流。详见[架构与能力边界](docs/architecture.md)。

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
