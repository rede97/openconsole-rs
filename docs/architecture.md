# openconsole-rs-core：控制台内核与无头入口

[同一个 Cargo 包](../crates/openconsole-core/Cargo.toml) 提供 Rust 库 `openconsole_rs_core` 和标准程序 `OpenConsole.exe`。标准程序通过 `run_headless()` 服务 ConPTY。[ReConsole](https://github.com/rede97/ReConsole) 的 Windows 宿主则通过 `run_persistent()` 让控制台独立于前端运行。两者复用同一个原生引擎，区别在于谁管理控制台的生命周期、输入和输出。每个独立控制台使用一个宿主进程。

## 为什么复用原生屏幕

如果宿主只能拿到 VT 字节流，为了让新前端看到当前屏幕，就要在前端离线时继续解析输出、维护另一份网格和光标。把原生读屏能力交给宿主后，ReConsole 可以在重新接入时通过 `Console::snapshot()` 读取活动屏幕，服务不必为每个后台会话运行第二套终端模拟器。省去的是常驻的中间状态及其同步成本；可选的滚动历史仍需单独分配内存。

## 标准程序：由调用方管理 ConPTY

```text
终端应用 ── conpty.dll ── OpenConsole.exe ── ConDrv ── Shell 及其子进程
        VT 双向流、信号、尺寸调整       控制台 API
```

应用显式加载随附的微软 `conpty.dll`。DLL 按固定文件名在同目录查找 `OpenConsole.exe`，以 `--headless` 启动并传入继承句柄。应用负责显示和用户交互；宿主维护原生字符网格、光标和主备屏。为兼容 `GetConsoleWindow()` 保留不可见窗口，不创建桌面终端界面。

[标准程序入口](../crates/openconsole-core/src/main.rs) 调用 `run_headless()`，由原生层解析 ConPTY 命令行。初始化失败时保留原生错误码。启动成功后只退出主线程，让 ConDrv 工作线程继续服务；从 `main` 正常返回会终止整个进程。关闭 ConPTY 时会话随之结束。

也可以让 `OpenConsole.exe --headless -- cmd.exe /d /q` 直接启动应用。调用方要保持输入管道打开并持续读取 VT 输出；写入命令后立即关闭管道可能提前结束会话。它不是用于捕获纯文本的命令包装器。

## Rust 库：由应用选择入口

在完整 Git 检出中将 `crates/openconsole-core` 作为 `openconsole-rs-core` 的 Cargo 路径依赖。库依赖固定版本的 `terminal` 子模块以及仓库根目录的版本信息，不能只复制 crate 目录。请从 `main` 选择一次[入口](../crates/openconsole-core/src/lib.rs)：

| 入口 | 调用方的责任 |
| --- | --- |
| `run_headless()` | 传入标准 ConPTY 命令行和继承句柄。无需自建事件循环。 |
| `run_local()` | 提供进程内 `Display` 回调、主线程事件循环和输入。用 `local_input()` 发送 UTF-8 VT 输入。 |
| `run_persistent()` | 自行提供命令行前缀、`Output`、可选的 `History` 回调和主线程循环。通过 `attach()` 独占输入，释放 `Attachment` 只分离该输入端。 |

### 两种宿主实现参考

- **同进程绘制**：[ConView 的 `openconsole-cpui` 入口](https://github.com/rede97/conview/blob/main/openconsole-cpui/src/main.rs) 在直接启动模式下调用 `run_local()`。`Display` 回调通知窗口更新，CPUI 从原生屏幕读取单元格、样式和光标，不需要另起宿主或从 VT 流重建屏幕。关闭本地窗口会结束该控制台。
- **独立运行**：[ReConsole 的 Windows 宿主](https://github.com/rede97/ReConsole) 在前端退出时释放 `Attachment`，继续维护原生屏幕并接收输出。新前端通过命名管道完成身份验证后，宿主在原控制台上重新调用 `attach()`。ConView 组合版也可以用 `start` 和 `attach` 体验这种模式，此时关窗只分离，Shell 和子进程无须重启。

开发自己的宿主时，可以按需选择进程内回调或设计跨进程接口。核心库负责控制台，宿主决定如何发现会话、保存历史和验证客户端。终端输入可以执行命令，向其他进程开放输入前必须限制调用者。

- `Console` 可读取尺寸和状态、调整网格或通过 `snapshot()` 读取活动屏幕。状态中的进度和命令结果来自应用报告，不能代替进程退出码。快照不等于完整滚动历史。
- `History` 只接收滚出主屏的行、清屏和连续性变化，并在解析安全点提交。重连直接读取当前原生屏幕，不保存一系列快照、重绘差量或尺寸变化。按需读屏与历史行相互独立。
- 原生初始化与应用循环可能并行，首个客户端就绪前查询可能返回 `E_PENDING`。输出、历史和显示回调可能持有控制台锁，必须迅速返回；不要在回调内再次调用控制台、等待客户端或绘制界面。
- [capture 示例](../crates/openconsole-core/examples/capture.rs) 把变化通知合并后交回主线程，向真实 `cmd.exe` 发送算式，再从活动屏幕读取结果。它不启动管道服务，也不解析输出流来推测屏幕内容。

## 构建和验证

[构建脚本](../crates/openconsole-core/build.rs) 在 Cargo 输出目录生成裁剪副本，交给 MSBuild 构建原生静态库。`terminal/` 保持只读。库通过 `links = "openconsole_core"` 提供原生链接信息。`OpenConsole` 目标单独嵌入字符串资源和上游清单，使用延迟加载；其他程序依赖库时不会自动套用这些设置。需要显式使用同一套资源的直接依赖方可在构建脚本中读取 `DEP_OPENCONSOLE_CORE_RESOURCE` 和 `DEP_OPENCONSOLE_CORE_MANIFEST`。

[打包脚本](../tools/package.sh) 使用固定版本、校验过哈希和微软签名的 `conpty.dll` 运行[原生探针](../tools/host-probe.cpp)。探针核对实际宿主映像，测试双向 Unicode、Ctrl+C、光标继承、主备屏切换、缩放、正常退出及主动关闭。屏幕内容通过控制台 API 读回，而不是仅检查 VT 字节。发行 ZIP 只包含标准程序和微软许可。
