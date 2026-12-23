# openconsole-rs 开发约定

## 项目边界

- 目标平台是 Windows x64、ARM64 / MSVC。一个宿主进程只服务一个控制台会话；会话可以包含 Shell 和它的子进程。不要引入常驻中介、第二套终端模拟器或跨会话全局管理进程。
- openconsole-rs 是项目名。保持 `OpenConsole.exe` 文件名，供应用随附的 `conpty.dll` 同目录查找。不要替换 Windows 系统文件，也不要把 `CreatePseudoConsole` 的系统回退当成测试成功。
- `OpenConsole.exe` 必须兼容上游 `--headless` 的参数、继承句柄、VT 输入输出、信号、resize 和关闭语义。首参数 `--persistent` 必须返回 87，不能让现有客户端在关闭后遗留进程。
- 不引入会话管理协议、网络监听、WebSocket 或远程访问。终端输入等同于以会话用户身份执行命令。

## 源码和构建

- `terminal/` 是微软 Terminal 的只读子模块，固定 `v1.25.2733.0`。不要在里面修改源码、工程或提交补丁。版本升级必须同步评估 gitlink、构建脚本、补丁定位和探针用到的私有 ABI。
- `crates/openconsole-core/` 是唯一的包，同时提供 Rust 库和 `OpenConsole.exe`。其 `src/main.rs` 是标准入口；控制台交给 ConDrv 工作线程后不能从 `main` 正常返回。C ABI 边界位于 `native/host_entry.cpp`，禁止 C++ 异常跨越 FFI。
- `native/build_common.rs` 负责依赖和工具链；`build.rs` 在 Cargo `OUT_DIR` 生成裁剪副本；`native/host.vcxproj` 编译静态库。宿主专用资源、清单和链接选项只应用于 `OpenConsole` 目标。修改覆盖逻辑时让无法定位的上游片段导致构建失败，禁止静默退回完整 GUI 宿主。
- 仅保留兼容 `GetConsoleWindow()` 所需的不可见 HWND 及消息泵。不要引入绘图引擎、字体渲染、桌面窗口或渲染线程。VT 数据传输不是图形渲染。
- 使用 Cargo、Git、NuGet、MSBuild 和 MSVC，构建与验证不调用 PowerShell。不要提交 `target/`、`artifacts/`、`obj/`、本地快捷方式、凭据或从其他项目复制的二进制文件。

## 验证

- 在仓库根目录运行 `cargo fmt --check`、`rustfmt --edition 2024 --check crates/openconsole-core/native/build_common.rs` 和 `cargo build --release --locked`。使用 README 中的 `capture` 示例验证库的直接读屏能力。
- 宿主行为改动按 README 编译并执行 `tools/host-probe.cpp`，实际使用匹配的微软 DLL。必须确认进程映像、双向 Unicode、Ctrl+C、主备屏读回、光标、缩放、正常退出和主动关闭。涉及直接启动时，还要通过保持打开的输入管道驱动 `--headless -- cmd.exe /d /q` 并检查错误退出码。
- 测内存时使用相同 DLL、尺寸与负载，交替执行多轮并单列宿主工作集与私有提交；不要把客户端、共享页或历史快照误算成每个会话的固定私有开销。
- 不把 VT 输出管道的内容当作宿主读回证据。用真实控制台 API 验证状态；历史、未支持的 VT 模式和前端特有状态必须分别说明局限。
