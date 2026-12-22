//! Run next to OpenConsole.exe. Only the host process handles returned by the
//! launcher are sampled; neither this driver nor its console clients count.
#[path = "../crates/openconsole-cli/src/launch.rs"]
mod launch;

use openconsole_rs_protocol::{client, generate_key, pipe};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetProcessHandleCount, GetProcessTimes, INFINITE, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};

const HELP: &str = "\
host-stress [options]  (JSON lines on stdout)
  --sessions N     concurrent hosts per workload (1..100, default 1)
  --history LIST   comma-separated budgets (default 0,256KiB,1MiB,4MiB)
  --repeat N       rounds, reversing budget order each round (default 1)
  --idle-ms N      detached cmd.exe idle interval (default 1000)
  --lines N        scrolling lines per console client (default 10000)
  --tui-ms N       alternate-screen repaint duration (default 1000)
  --cycles N       resize + reconnect cycles per session (default 10)
  --drop-every N   close VT without detach every N cycles (default 10, 0 disables)
  --sample-ms N    intermediate sampling interval for long phases (default 60000)
CPU is the host's user + kernel time between samples, 100% = one logical core.
Latency runs from session.attach through the final marked TUI row in VT replay.";

struct Options {
    sessions: u32,
    budgets: Vec<usize>,
    repeat: u32,
    idle_ms: u32,
    lines: u32,
    tui_ms: u32,
    cycles: u32,
    drop_every: u32,
    sample_ms: u32,
}

fn number(s: &str) -> io::Result<u32> {
    s.parse().map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("expected a nonnegative integer, got {s}"),
        )
    })
}

impl Options {
    fn parse(args: &[String]) -> io::Result<Self> {
        let mut opts = Self {
            sessions: 1,
            budgets: vec![0, 256 << 10, 1 << 20, 4 << 20],
            repeat: 1,
            idle_ms: 1000,
            lines: 10000,
            tui_ms: 1000,
            cycles: 10,
            drop_every: 10,
            sample_ms: 60000,
        };
        for pair in args.chunks(2) {
            let [flag, value] = pair else {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "missing option value",
                ));
            };
            match flag.as_str() {
                "--sessions" => opts.sessions = number(value)?,
                "--history" => {
                    opts.budgets = value
                        .split(',')
                        .map(pipe::history_bytes)
                        .collect::<io::Result<_>>()?
                }
                "--repeat" => opts.repeat = number(value)?,
                "--idle-ms" => opts.idle_ms = number(value)?,
                "--lines" => opts.lines = number(value)?,
                "--tui-ms" => opts.tui_ms = number(value)?,
                "--cycles" => opts.cycles = number(value)?,
                "--drop-every" => opts.drop_every = number(value)?,
                "--sample-ms" => opts.sample_ms = number(value)?,
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        format!("unknown option {flag}\n{HELP}"),
                    ));
                }
            }
        }
        if !(1..=100).contains(&opts.sessions)
            || opts.repeat == 0
            || opts.cycles == 0
            || opts.lines == 0
            || opts.idle_ms == 0
            || opts.tui_ms == 0
            || opts.sample_ms == 0
        {
            return Err(io::Error::new(ErrorKind::InvalidInput, HELP));
        }
        Ok(opts)
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

// Enroll the driver *before* spawning. Even a Ctrl+C, broken output pipe or
// failure halfway through startup then reaps this run's entire process tree.
fn contain_run() -> io::Result<()> {
    unsafe {
        let job = owned(CreateJobObjectW(null(), null()))?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ))?;
        check(AssignProcessToJobObject(
            job.as_raw_handle(),
            GetCurrentProcess(),
        ))?;
        // Closing it earlier would also kill the driver. This non-inheritable
        // handle must live until process teardown, including error reporting.
        std::mem::forget(job);
    }
    Ok(())
}

fn cmd_exe() -> io::Result<PathBuf> {
    let mut path = [0u16; 32768];
    let n = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    if n == 0 || n >= path.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(OsString::from_wide(&path[..n])).join("cmd.exe"))
}

// Out-of-band barriers keep the entire scroll/repaint interval detached.
// Auto-reset events remember a signal even if the other side isn't waiting yet.
struct Gates {
    advance: OwnedHandle,
    done: OwnedHandle,
}

impl Gates {
    fn open(name: &str, child: bool) -> io::Result<Self> {
        let event = |suffix| {
            let wide: Vec<_> = format!("Local\\reconsole-stress-{name}-{suffix}\0")
                .encode_utf16()
                .collect();
            let h = owned(unsafe { CreateEventW(null(), 0, 0, wide.as_ptr()) })?;
            if (unsafe { GetLastError() } == ERROR_ALREADY_EXISTS) != child {
                return Err(io::Error::other("unexpected stress barrier owner"));
            }
            Ok(h)
        };
        Ok(Self {
            advance: event("advance")?,
            done: event("done")?,
        })
    }

    fn barrier(&self) -> io::Result<()> {
        unsafe {
            check(SetEvent(self.done.as_raw_handle()))?;
            if WaitForSingleObject(self.advance.as_raw_handle(), INFINITE) != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

const MARKER: &str = "RC_STRESS_FRAME_END";

// The same executable, launched as the real ConDrv client by OpenConsole.
fn worker(name: &str, lines: u32, tui_ms: u32) -> io::Result<()> {
    let gates = Gates::open(name, true)?;
    let out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let mut wide = Vec::new();
    let mut send = |text: &str| -> io::Result<()> {
        wide.clear();
        wide.extend(text.encode_utf16());
        let mut n = 0;
        check(unsafe { WriteConsoleW(out, wide.as_ptr(), wide.len() as u32, &mut n, null()) })?;
        if n as usize != wide.len() {
            return Err(ErrorKind::WriteZero.into());
        }
        Ok(())
    };
    send("\x1b[2J\x1b[H")?;
    gates.barrier()?;
    let mut text = String::with_capacity(4096);
    for i in 1..=lines {
        write!(
            text,
            "row-{i:010} 中文 Ω 0123456789 abcdefghijklmnopqrstuvwxyz\r\n"
        )
        .unwrap();
        if i % 64 == 0 || i == lines {
            send(&text)?;
            text.clear();
        }
    }
    gates.barrier()?;
    send("\x1b[?1049h\x1b[?25l")?;
    let end = Instant::now() + Duration::from_millis(tui_ms.into());
    let mut frame = 0u64;
    while frame == 0 || Instant::now() < end {
        text.clear();
        text.push_str("\x1b[?2026h");
        for row in 1..25 {
            let color = 31 + (frame + row) % 6;
            write!(text, "\x1b[{row};1H\x1b[{color}mPanel {row:02} | frame {frame:08} | 0123456789 abcdefghijklmnopqrstuvwxyz").unwrap();
        }
        text.push_str("\x1b[0m\x1b[?2026l");
        send(&text)?;
        frame += 1;
        thread::sleep(Duration::from_millis(33).min(end.saturating_duration_since(Instant::now())));
    }
    send(&format!("\x1b[25;1H{MARKER}"))?;
    // Verify the committed cells independently of the driver's replay timing.
    let mut cells = [0u16; MARKER.len()];
    let mut n = 0;
    check(unsafe {
        ReadConsoleOutputCharacterW(
            out,
            cells.as_mut_ptr(),
            cells.len() as u32,
            COORD { X: 0, Y: 24 },
            &mut n,
        )
    })?;
    if n as usize != cells.len() || !cells.into_iter().eq(MARKER.encode_utf16()) {
        return Err(io::Error::other("missing TUI marker in native console"));
    }
    gates.barrier()?;
    send("\x1b[?25h\x1b[?1049l")
}

struct Host<'a> {
    session: pipe::Session<'a>,
    process: OwnedHandle,
    pid: u32,
    cpu: Option<(Instant, u64)>,
    threads: u32,
}

impl<'a> Host<'a> {
    fn start(
        image: &Path,
        session: pipe::Session<'a>,
        budget: usize,
        args: &[OsString],
    ) -> io::Result<Self> {
        let (process, pid) = launch::spawn(image, session, 80, 25, budget, args)?;
        let host = Self {
            session,
            process,
            pid,
            cpu: None,
            threads: 0,
        };
        let deadline = Instant::now() + client::TIMEOUT;
        loop {
            match client::request(session, "session.info", Value::Null, Some(pid), deadline) {
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock) => {
                    if unsafe { WaitForSingleObject(host.process.as_raw_handle(), 10) }
                        != WAIT_TIMEOUT
                    {
                        return Err(io::Error::other(format!(
                            "host {pid} failed during startup"
                        )));
                    }
                }
                Ok(info) if info["history"]["budget_bytes"] == budget => return Ok(host),
                Ok(_) => return Err(io::Error::other("wrong history budget")),
                Err(e) => return Err(e),
            }
        }
    }

    fn request(&self, method: &str, params: Value) -> io::Result<Value> {
        client::request(
            self.session,
            method,
            params,
            Some(self.pid),
            Instant::now() + client::TIMEOUT,
        )
    }

    fn attach(&self) -> io::Result<File> {
        self.request("session.attach", Value::Null)?;
        pipe::open_overlapped(self.session, "vt", Some(self.pid))
    }

    fn release(&self, vt: File, abrupt: bool) -> io::Result<()> {
        if !abrupt {
            self.request("session.detach", Value::Null)?;
        }
        drop(vt);
        let deadline = Instant::now() + client::TIMEOUT;
        loop {
            let info = client::request(
                self.session,
                "session.info",
                Value::Null,
                Some(self.pid),
                deadline,
            )?;
            if info["attached"] == false {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_exit(&self) -> io::Result<()> {
        if unsafe { WaitForSingleObject(self.process.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
            return Err(io::Error::other(format!(
                "host {} failed to exit",
                self.pid
            )));
        }
        Ok(())
    }
}

// Match across pipe reads without retaining a transcript. Count bytes through
// the marker, not trailing mode sequences that might arrive in a later read.
fn receive(vt: &File, marker: &[u8]) -> io::Result<usize> {
    let deadline = Instant::now() + client::TIMEOUT;
    let mut buf = [0; 16384];
    let (mut pending, mut total) = (0, 0);
    loop {
        let ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if ms == 0 {
            return Err(ErrorKind::TimedOut.into());
        }
        let n = pipe::read(vt, &mut buf[pending..], ms)?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let end = pending + n;
        if let Some(i) = buf[..end].windows(marker.len()).position(|s| s == marker) {
            return Ok(total - pending + i + marker.len());
        }
        pending = end.min(marker.len() - 1);
        buf.copy_within(end - pending..end, 0);
        total += n;
    }
}

fn cpu_ticks(process: HANDLE) -> io::Result<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    check(unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) })?;
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(ticks(kernel) + ticks(user))
}

fn sample(hosts: &mut [Host<'_>], phase: &str) -> io::Result<()> {
    // One process-list snapshot for the entire cohort, not one per PID.
    let snap = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut remaining = hosts.len();
    check(unsafe { Process32FirstW(snap.as_raw_handle(), &mut entry) })?;
    loop {
        if let Some(host) = hosts.iter_mut().find(|h| h.pid == entry.th32ProcessID) {
            host.threads = entry.cntThreads;
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
        check(unsafe { Process32NextW(snap.as_raw_handle(), &mut entry) })?;
    }
    for h in hosts {
        let process = h.process.as_raw_handle();
        let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
        let mut handles = 0;
        unsafe {
            check(GetProcessMemoryInfo(
                process,
                (&raw mut memory).cast(),
                size_of_val(&memory) as u32,
            ))?;
            check(GetProcessHandleCount(process, &mut handles))?;
        }
        let now = Instant::now();
        let ticks = cpu_ticks(process)?;
        let previous = h.cpu.replace((now, ticks));
        let elapsed = previous.map(|(time, _)| (now - time).as_secs_f64() * 1000.0);
        let cpu = previous.map(|(_, old)| (ticks - old) as f64 / 10000.0);
        let info = h.request("session.info", Value::Null)?;
        writeln!(
            io::stdout(),
            "{}",
            json!({
                "phase":phase, "host_pid":h.pid, "session":h.session.name,
                "private_bytes":memory.PrivateUsage, "ws_bytes":memory.WorkingSetSize,
                "peak_ws_bytes":memory.PeakWorkingSetSize, "handles":handles, "threads":h.threads,
                "elapsed_ms":elapsed, "cpu_ms":cpu,
                "cpu_pct_one_core":cpu.zip(elapsed).map(|(c, t)| 100.0 * c / t),
                "attached":info["attached"], "history":info["history"]
            })
        )?;
    }
    Ok(())
}

fn wait_workers(
    hosts: &mut [Host<'_>],
    gates: &[Gates],
    phase: &str,
    timeout: Duration,
    interval: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut next = Instant::now() + interval;
    for (i, g) in gates.iter().enumerate() {
        let handles = [g.done.as_raw_handle(), hosts[i].process.as_raw_handle()];
        loop {
            let ms = deadline
                .min(next)
                .saturating_duration_since(Instant::now())
                .as_millis();
            match unsafe {
                WaitForMultipleObjects(
                    2,
                    handles.as_ptr(),
                    0,
                    ms.min((INFINITE - 1) as u128) as u32,
                )
            } {
                WAIT_OBJECT_0 => break,
                WAIT_TIMEOUT if Instant::now() < deadline => {
                    sample(hosts, phase)?;
                    next = Instant::now() + interval;
                }
                _ => {
                    return Err(io::Error::other(format!(
                        "host {} stalled or exited during {phase}",
                        hosts[i].pid
                    )));
                }
            }
        }
    }
    sample(hosts, phase)
}

fn advance(gates: &[Gates]) -> io::Result<()> {
    for g in gates {
        check(unsafe { SetEvent(g.advance.as_raw_handle()) })?;
    }
    Ok(())
}

fn reconnect(hosts: &mut [Host<'_>], opts: &Options, budget: usize) -> io::Result<()> {
    let mut latency = Vec::new();
    let mut bytes = 0u64;
    let mut streams = Vec::with_capacity(hosts.len());
    for cycle in 1..=opts.cycles {
        let (cols, rows) = if cycle % 2 == 1 { (120, 36) } else { (80, 25) };
        for h in &*hosts {
            h.request("session.resize", json!({"cols":cols, "rows":rows}))?;
            let info = h.request("session.info", Value::Null)?;
            if info["cols"] != cols || info["rows"] != rows {
                return Err(io::Error::other(format!(
                    "host {} failed resize {cycle}",
                    h.pid
                )));
            }
            let start = Instant::now();
            let vt = h.attach()?;
            bytes += receive(&vt, MARKER.as_bytes())? as u64;
            latency.push(start.elapsed().as_micros() as u64);
            streams.push(vt);
        }
        if cycle == 1 || cycle == opts.cycles {
            sample(hosts, "attached")?;
        }
        let abrupt = opts.drop_every != 0 && cycle % opts.drop_every == 0;
        for (h, vt) in hosts.iter().zip(streams.drain(..)) {
            h.release(vt, abrupt)?;
        }
        if cycle == 1 || cycle == opts.cycles {
            sample(hosts, "detached")?;
        }
    }
    latency.sort_unstable();
    let n = latency.len();
    let percentile = |p: usize| latency[(n * p).div_ceil(100) - 1];
    writeln!(
        io::stdout(),
        "{}",
        json!({
            "phase":"reconnect", "budget_bytes":budget, "samples":n,
            "abrupt_drops":opts.cycles.checked_div(opts.drop_every).unwrap_or(0) as usize * hosts.len(),
            "mean_bytes_through_marker":bytes / n as u64,
            "first_screen_us":{"p50":percentile(50), "p95":percentile(95), "p99":percentile(99), "max":latency[n-1]}
        })
    )
}

fn run(opts: &Options, budget: usize, round: u32) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let image = exe.with_file_name("OpenConsole.exe");
    let scope = pipe::Namespace::current("host-stress")?;
    let nonce = u64::from_le_bytes(generate_key()?[..8].try_into().unwrap());
    let names: Vec<_> = (0..opts.sessions)
        .map(|i| format!("{nonce:016x}-{i}"))
        .collect();
    let mut hosts = Vec::with_capacity(names.len());
    let interval = Duration::from_millis(opts.sample_ms.into());
    writeln!(
        io::stdout(),
        "{}",
        json!({
            "phase":"start", "round":round, "sessions":opts.sessions, "budget_bytes":budget,
            "idle_ms":opts.idle_ms, "lines":opts.lines, "tui_ms":opts.tui_ms,
            "cycles":opts.cycles, "drop_every":opts.drop_every
        })
    )?;
    let shell = [cmd_exe()?.into_os_string(), "/d".into(), "/q".into()];
    for name in &names {
        let h = Host::start(&image, scope.session(name, None)?, budget, &shell)?;
        let vt = h.attach()?;
        // The input echo contains a caret; only a running cmd can emit the marker.
        pipe::write_all(&vt, b"echo RC_SHELL^_READY\r", 5000)?;
        receive(&vt, b"RC_SHELL_READY")?;
        h.release(vt, false)?;
        hosts.push(h);
    }
    sample(&mut hosts, "idle_ready")?;
    let end = Instant::now() + Duration::from_millis(opts.idle_ms.into());
    while Instant::now() < end {
        // Exclude session.info and the time spent printing the previous sample.
        // The only activity during the idle interval is external observation.
        for h in &mut hosts {
            h.cpu = Some((Instant::now(), cpu_ticks(h.process.as_raw_handle())?));
        }
        thread::sleep(interval.min(end.saturating_duration_since(Instant::now())));
        sample(&mut hosts, "idle")?;
    }
    for h in &hosts {
        h.request("session.terminate", Value::Null)?;
    }
    for h in hosts.drain(..) {
        h.wait_exit()?;
    }

    let mut gates = Vec::with_capacity(names.len());
    for name in &names {
        gates.push(Gates::open(name, false)?);
        let args = [
            exe.as_os_str().to_owned(),
            "--worker".into(),
            name.into(),
            opts.lines.to_string().into(),
            opts.tui_ms.to_string().into(),
        ];
        hosts.push(Host::start(
            &image,
            scope.session(name, None)?,
            budget,
            &args,
        )?);
    }
    let slack = Duration::from_secs(30);
    wait_workers(&mut hosts, &gates, "ready", slack, interval)?;
    advance(&gates)?;
    let scroll_limit =
        slack + Duration::from_millis(u64::from(opts.lines) * u64::from(opts.sessions));
    wait_workers(&mut hosts, &gates, "scroll", scroll_limit, interval)?;
    advance(&gates)?;
    wait_workers(
        &mut hosts,
        &gates,
        "tui",
        slack + Duration::from_millis(opts.tui_ms.into()),
        interval,
    )?;
    reconnect(&mut hosts, opts, budget)?;
    advance(&gates)?;
    for h in hosts {
        h.wait_exit()?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [flag, name, lines, tui_ms] = args.as_slice()
        && flag == "--worker"
        && pipe::valid_name(name)
    {
        return worker(name, number(lines)?, number(tui_ms)?);
    }
    if matches!(args.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        return writeln!(io::stdout(), "{HELP}");
    }
    let mut opts = Options::parse(&args)?;
    contain_run()?;
    for round in 1..=opts.repeat {
        for &budget in &opts.budgets {
            run(&opts, budget, round)?;
        }
        opts.budgets.reverse();
    }
    Ok(())
}
