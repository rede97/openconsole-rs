# openconsole-rs

A headless Windows console host built from [Windows Terminal v1.25.2733.0](https://github.com/microsoft/terminal/releases/tag/v1.25.2733.0) with a Rust entry point. Run a shell or TUI without a window and reconnect to the same process.

[Download the x64 or ARM64 ZIP](https://github.com/rede97/openconsole-rs/releases/latest) and extract it. Only `conpty.dll` is signed by Microsoft. The two executables are built by this project.

## Persistent sessions

From the extracted directory in `cmd.exe`:

```cmd
OpenConsole.exe --persistent work -- cmd.exe /d /q
openconsole-cli attach work
```

Press **Ctrl+]** to detach. Run `openconsole-cli attach work` to reconnect, `openconsole-cli snapshot work` to read the screen, or `openconsole-cli kill work` to stop the session. History is off by default; add `--history 1MiB` before `--` to enable it.

The host runs independently of the CLI and DLL. Access is local to the same Windows user, logon and integrity level. For an additional credential, use `--key-file PATH` on creation and on each client command. See the [local protocol](docs/architecture.md).

With history enabled, compatible [ConView](https://github.com/rede97/conview) clients can scroll back through output produced while detached. The host sends the current screen first; older main-screen rows are fetched on demand with their colors and text styles, without replaying old commands. Plain-text exports and raw VT clients need no style support.

Applications can report progress (`OSC 9;4`) and shell command results (`OSC 133;C` / `D`). ConView restores the last reported state on reconnect even with history off. These are display hints, not proof that a process succeeded.

Local windows and persistent sessions use `TERM=xterm-256color` when the launcher leaves `TERM` unset, empty or `dumb`, so programs such as `clear` can emit terminal commands. Other terminal types and external ConPTY sessions keep their inherited settings.

## Monitor without attaching

Run `openconsole-cli list` for accessible sessions or `openconsole-cli info work` for one. On supporting hosts, `telemetry` reports application progress/errors, the latest shell command state and exit code, and VT output bytes per second. No viewer or history recording is required. A quiet terminal may still be computing; older hosts omit `telemetry`.

## ConPTY compatibility

Keep `OpenConsole.exe` next to the bundled `conpty.dll` in your application's directory. Standard `--headless` sessions do not persist. Never replace Windows system files.

## Rust crates

- `openconsole-rs-protocol`: [Windows client SDK](crates/openconsole-protocol/README.md). No Terminal checkout or native host build.
- `openconsole-rs-core`: process-wide ConDrv runtime and [capture example](crates/openconsole-core/examples/capture.rs). No IPC or protocol dependency.
- `openconsole-rs-host`: `OpenConsole.exe`, including local IPC, authentication and bounded history.
- `openconsole-rs-cli`: `openconsole-cli.exe` and the stress probe.

For a custom host, use the Core crate from this checkout with the static MSVC runtime. The example runs a real shell and reads its active screen without a pipe or VT parser:

```cmd
cargo run --release -p openconsole-rs-core --example capture -- --capture -- cmd.exe /d /q
```

Core supports one console per process. `run_local` exposes committed styled rows, cursor and input modes to an in-process `Display`, without a second VT parser or a pipe. Callbacks run under the console lock: enqueue work and render later. The optional `openconsole-cpui.exe` build lives in [ConView](https://github.com/rede97/conview); the normal `OpenConsole.exe` build remains headless.

## Build

Install Git, stable Rust (MSVC), Visual Studio C++ tools for x64 or ARM64, and Windows SDK 10.0.26100.0. Run `cargo build --release --locked` from a Git clone. The build checks the [pinned tag](terminal.version) against the `terminal` submodule commit.

CI verifies the official [ConPTY package](https://github.com/microsoft/terminal/releases/download/v1.25.2733.0/Microsoft.Windows.Console.ConPTY.1.25.260930003.nupkg) and DLL checksums, Microsoft Authenticode signature and host compatibility before packaging. Local Cargo builds do not download the DLL.

[Microsoft Terminal license](LICENSE-Microsoft-Terminal)
