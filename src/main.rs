#![forbid(unsafe_code)]

mod app;
mod config;
mod parser;
mod pty;
mod render;
mod terminal;

use std::error::Error;
use std::ffi::OsString;
use std::path::Path;

use app::StRustApp;
use pty::{PtySession, UiEvent};
use render::Renderer;
use softbuffer::Context;
use terminal::Terminal;
use winit::event_loop::EventLoop;

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let (program, args) = parse_command();
    let renderer = Renderer::new()?;
    let cols = config::DEFAULT_COLS;
    let rows = config::DEFAULT_ROWS;

    let event_loop = EventLoop::<UiEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    // softbuffer's platform error may contain raw Wayland/X11 handles and is
    // therefore not necessarily Send + Sync. Convert it to an owned I/O error
    // at this single-threaded initialization boundary; the rest of the app can
    // keep a Send + Sync error type for its worker-thread-facing APIs.
    let context = Context::new(event_loop.owned_display_handle())
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let pty = PtySession::spawn(program, args, cols, rows, proxy)?;
    let terminal = Terminal::new(cols, rows);
    let mut app = StRustApp::new(context, renderer, terminal, pty);

    event_loop.run_app(&mut app)?;
    Ok(())
}

fn parse_command() -> (OsString, Vec<OsString>) {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Only recognize terminal flags before the command separator. Arguments
    // after `-e` belong to the child process and must not be consumed here.
    if matches!(args.first().and_then(|arg| arg.to_str()), Some("--help" | "-h")) {
        print_help();
        std::process::exit(0);
    }
    if matches!(args.first().and_then(|arg| arg.to_str()), Some("--version" | "-v")) {
        println!("{} {}", config::APP_NAME, env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
    }

    if let Some(index) = args.iter().position(|arg| arg == "-e" || arg == "--execute") {
        if let Some(program) = args.get(index + 1) {
            return (program.clone(), args[index + 2..].to_vec());
        }
        eprintln!("st-rust: -e requires a program");
        print_help();
        std::process::exit(2);
    }

    let shell = std::env::var_os("SHELL")
        .filter(|path| Path::new(path).is_file())
        .unwrap_or_else(|| OsString::from(config::DEFAULT_SHELL));
    (shell, Vec::new())
}

fn print_help() {
    println!("{} - small Rust terminal emulator", config::APP_NAME);
    println!("Usage: st-rust [-e program [arguments...]]");
    println!("       st-rust --help | --version");
}
