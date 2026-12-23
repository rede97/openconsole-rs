# openconsole-rs-core：控制台内核与无头入口

[同一个 Cargo 包](../crates/openconsole-core/Cargo.toml) 提供 Rust 库 `openconsole_rs_core` 和标准程序 `OpenConsole.exe`。两种用法共享微软原生控制台引擎。一个进程只能初始化一个控制台；多个独立控制台需要多个宿主进程。

## 标准程序：由调用方管理 ConPTY

```text
终端应用 ── conpty.dll ── OpenConsole.exe ── ConDrv ── Shell 及其子进程
        VT 双向流、信号、尺寸调整       控制台 API
```

应用显式加载随附的微软 `conpty.dll`。DLL 按固定文件名在同目录查找 `OpenConsole.exe`，以 `--headless` 启动并传入继承句柄。应用负责显示和用户交互；宿主维护原生字符网格、光标和主备屏。为兼容 `GetConsoleWindow()` 保留不可见窗口，不创建桌面终端界面。

[程序入口](../crates/openconsole-core/src/main.rs) 拒绝首参数 `--persistent`（退出码 `87`），避免它被原生解析器当作待执行命令。其余命令行交给 `run_headless()`，由原生层解析。初始化失败时保留原生错误码。启动成功后只退出主线程，让 ConDrv 工作线程继续服务；从 `main` 正常返回会终止整个进程。关闭使用上游语义，不保留可供重连的会话。

也可以让 `OpenConsole.exe --headless -- cmd.exe /d /q` 直接启动应用。调用方要保持输入管道打开并持续读取 VT 输出；写入命令后立即关闭管道可能提前结束会话。它不是用于捕获纯文本的命令包装器。

## Rust 库：由应用选择入口

在完整 Git 检出中将 `crates/openconsole-core` 作为 `openconsole-rs-core` 的 Cargo 路径依赖。库依赖固定版本的 `terminal` 子模块以及仓库根目录的版本信息，不能只复制 crate 目录。请从 `main` 选择一次[入口](../crates/openconsole-core/src/lib.rs)：

| 入口 | 调用方的责任 |
| --- | --- |
| `run_headless()` | 传入标准 ConPTY 命令行和继承句柄。无需自建事件循环。 |
| `run_local()` | 提供进程内 `Display` 回调、主线程事件循环和输入。用 `local_input()` 发送 UTF-8 VT 输入。 |
| `run_persistent()` | 自行提供命令行前缀、`Output`、可选的 `History` 回调和主线程循环。通过 `attach()` 独占输入，释放 `Attachment` 只分离该输入端。 |

`run_persistent()` 是库的进程内接口，不是 `OpenConsole.exe` 的命令行选项。库不提供远程接入、鉴权、会话发现、历史存储或客户端协议。应用如果向其他进程开放输入，需要自行限制调用者；终端输入可以执行命令。

- `Console` 可读取尺寸和状态、调整网格或通过 `snapshot()` 读取活动屏幕。状态中的进度和命令结果来自应用报告，不能代替进程退出码。快照不等于完整滚动历史。
- 原生初始化与应用循环可能并行，首个客户端就绪前查询可能返回 `E_PENDING`。输出、历史和显示回调可能持有控制台锁，必须迅速返回；不要在回调内再次调用控制台、等待客户端或绘制界面。
- [capture 示例](../crates/openconsole-core/examples/capture.rs) 把变化通知合并后交回主线程，向真实 `cmd.exe` 发送算式，再从活动屏幕读取结果。它不启动管道服务，也不解析输出流来推测屏幕内容。

## 构建和验证

[构建脚本](../crates/openconsole-core/build.rs) 在 Cargo 输出目录生成裁剪副本，交给 MSBuild 构建原生静态库。`terminal/` 保持只读。库通过 `links = "openconsole_core"` 提供原生链接信息。`OpenConsole` 目标单独嵌入字符串资源和上游清单，使用延迟加载；其他程序依赖库时不会自动套用这些设置。需要显式使用同一套资源的直接依赖方可在构建脚本中读取 `DEP_OPENCONSOLE_CORE_RESOURCE` 和 `DEP_OPENCONSOLE_CORE_MANIFEST`。

[打包脚本](../tools/package.sh) 使用固定版本、校验过哈希和微软签名的 `conpty.dll` 运行[原生探针](../tools/host-probe.cpp)。探针核对实际宿主映像，测试双向 Unicode、Ctrl+C、光标继承、主备屏切换、缩放、正常退出及主动关闭。屏幕内容通过控制台 API 读回，而不是仅检查 VT 字节。发行 ZIP 只包含标准程序和微软许可。
