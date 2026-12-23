# openconsole-rs-protocol

A Windows Rust SDK for [openconsole-rs](https://github.com/rede97/openconsole-rs) local sessions. No native host build, GUI, CLI subprocess or network listener.

Place the matching `OpenConsole.exe` or `openconsole-cpui.exe` next to your application in a trusted directory. Start a session from `cmd.exe` with `OpenConsole.exe --persistent work -- cmd.exe /d /q`. Only those two adjacent image names are accepted.

```rust,no_run
use openconsole_rs_protocol::Client;

fn main() -> std::io::Result<()> {
    let client = Client::connect("work")?;
    println!("Host PID: {}", client.pid());
    println!("{}", client.snapshot()?);

    let vt = client.attach()?;
    vt.write_all(b"echo hello\r", 1_000)?;
    let mut output = [0u8; 8192];
    let n = vt.read(&mut output, 5_000)?;
    // Feed output[..n] to your terminal parser, including the initial snapshot.
    // A real client keeps reading and replies to terminal queries.
    drop(vt); // Detach without terminating the shell.
    Ok(())
}
```

Use `Client::connect_in(namespace, name, Some(key_file))` for a protected session. Credentials use current-user Windows DPAPI. Never pass raw secret bytes on a command line. The client verifies the local host image and Windows identity and pins the host PID. A PID is not a credential. Input grants command execution as the session user.

The low-level `client`, `pipe`, `credential` and `handoff` modules expose the [v1 protocol](https://github.com/rede97/openconsole-rs/blob/main/docs/architecture.md) for launchers and clients that negotiate framed VT, history or activity events.
