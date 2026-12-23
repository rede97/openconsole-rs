#![windows_subsystem = "windows"]

fn main() {
    // Never let the native parser treat a persistence request as a command.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--persistent")
    {
        std::process::exit(87); // ERROR_INVALID_PARAMETER
    }
    openconsole_rs_core::run_headless()
}
