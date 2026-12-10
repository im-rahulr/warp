//! warp-nano: a from-scratch Rust rewrite of the Warp CLI surface (no Oz).
//!
//! Selected behaviors (nanolize scope = "warp cli only"):
//! - `warp --warpctrl <warpctrl args>` and `warpctrl` argv0 mode: the full
//!   local-control client (84 actions) against a running Warp app.
//! - `warp completions <shell>`, `warp --dump-debug-info`,
//!   `warp --dump-settings-schema [path]`, `warp --print-telemetry-events`,
//!   `--version`/`-V`, `--help`.
//! - Hidden app/worker arguments are still parsed (so scripts probing them
//!   behave the same), but workers and GUI launch are not included: workers
//!   exit with a clear error, bare `warp` prints help (mirroring upstream's
//!   standalone-CLI-binary path), and URL arguments error instead of opening
//!   the GUI.
//!
//! Explicitly excluded: all Oz cloud-agent subcommands (`agent`, `run`,
//! `environment`, `secret`, ...). Passing one is a clap "unrecognized
//! subcommand" error, exactly as if it never existed.

// Protocol types intentionally mirror upstream's full wire surface even
// where this client only passes JSON through, hence dead code beyond use.
#![allow(dead_code)]

mod catalog;
mod client;
mod control;
mod discovery;
mod proto;
mod term;
mod theme;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::aot::{generate, Shell};

use control::ControlArgs;

fn main() -> ExitCode {
    ExitCode::from(run())
}

fn run() -> u8 {
    // argv0 `warpctrl*` mode: standalone local-control client binary.
    if let Some(name) = binary_name() {
        if name.starts_with("warpctrl") {
            let args = ControlArgs::try_parse_from(std::env::args_os().collect(), &name)
                .unwrap_or_else(|err| err.exit());
            return control::run(args, &channel());
        }
    }

    // `--warpctrl` wrapper mode, dispatched before the normal parser
    // (same order as upstream app startup).
    if let Some(result) = ControlArgs::try_parse_control_mode_from(std::env::args_os()) {
        let args = result.unwrap_or_else(|err| err.exit());
        return control::run(args, &channel());
    }

    // Oz subcommands do not exist in this build. Reject them explicitly
    // (clap-style, exit 2) instead of letting them be swallowed as URL
    // positionals — the same pre-parse special-casing upstream uses for
    // feature-flag-gated subcommands.
    if let Some(name) = first_oz_subcommand() {
        let bin_name = binary_name().unwrap_or_else(|| "warp".to_owned());
        eprintln!("error: unrecognized subcommand '{name}'\n\nUsage: {bin_name} [OPTIONS] [COMMAND]\n\nFor more information, try '--help'.");
        return 2;
    }

    let args = WarpArgs::from_env();
    match args.command {
        Some(WarpCommand::Worker(worker)) => run_worker_command(&worker),
        Some(WarpCommand::Completions { shell }) => generate_completions_to_stdout(shell),
        Some(WarpCommand::DumpDebugInfo) => dump_debug_info(),
        Some(WarpCommand::DumpSettingsSchema { output_path }) => {
            dump_settings_schema(output_path.as_deref())
        }
        Some(WarpCommand::PrintTelemetryEvents) => {
            // The nano CLI records no telemetry events.
            println!("[]");
            0
        }
        Some(WarpCommand::Ui) => run_ui(),
        Some(WarpCommand::Term) => term::run(),
        None => {
            if !args.app.urls.is_empty() {
                eprintln!(
                    "error: opening URLs in Warp requires the Warp GUI, which is not included in warp-nano (CLI only).\n\
                     The URL(s) were not opened: {}",
                    args.app.urls.join(", ")
                );
                return 1;
            }
            // Upstream prints help instead of launching the GUI when run as a
            // standalone CLI binary (argv0 `oz*`, $WARP_CLI_MODE, or the
            // `standalone` feature). warp-nano is always a CLI binary.
            match WarpArgs::clap_command().print_help() {
                Ok(()) => {
                    println!();
                    0
                }
                Err(_) => 1,
            }
        }
    }
}

// ------------------------------------------------------------------- args

/// Options related to the parent process that spawned this Warp instance.
#[derive(Debug, Default, Clone, Args)]
pub struct ParentOpts {
    /// The ID of the Warp process that spawned this one (hidden; parsed for
    /// parity, unused by the CLI-only binary).
    #[arg(long = "parent-pid", hide = true)]
    pub pid: Option<u32>,

    /// Windows process handle of the parent (hidden; parsed for parity).
    #[cfg(windows)]
    #[arg(long = "parent-handle", hide = true)]
    pub handle: Option<String>,
}

/// Flags for the Warp application (parsed for parity; GUI-only effects are
/// not performed by this CLI-only binary).
#[derive(Debug, Default, Clone, Args)]
pub struct AppArgs {
    /// True if this instance was launched at the end of the auto-update process.
    #[arg(long = "finish-update", hide = true)]
    pub finish_update: bool,

    #[clap(flatten)]
    pub parent: ParentOpts,

    /// URLs to open in Warp. Opening them requires the GUI (see `run`).
    #[arg(hide = true)]
    pub urls: Vec<String>,
}

/// Normal argument parser for the Warp CLI binary (Oz subcommands removed).
#[derive(Debug, Default, Parser, Clone)]
#[command(
    name = "warp",
    display_name = "warp",
    about = "Warp command-line interface\n\n\
             This nano build contains the Warp CLI only: control a running Warp app\n\
             with --warpctrl (or a `warpctrl` symlink), generate shell completions,\n\
             and dump debug/settings information. The Warp GUI and Oz cloud-agent\n\
             commands are not included.",
    subcommand_precedence_over_arg = true
)]
pub struct WarpArgs {
    /// Enable debug logging (accepted for parity; no-op in the nano binary).
    #[arg(long = "debug", global = true, help = "Enable debug logging")]
    pub debug: bool,

    /// API key for server authentication (parsed for parity with upstream's
    /// global options; unused — there are no server-backed Oz commands here).
    #[arg(long = "api-key", global = true, env = "WARP_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,

    /// Set the output format (parsed for parity; `--warpctrl` mode has its
    /// own `--output-format` on its separate parser).
    #[arg(
        long = "output-format",
        global = true,
        value_enum,
        default_value_t = control::OutputFormat::Pretty,
        env = "WARP_OUTPUT_FORMAT"
    )]
    pub output_format: control::OutputFormat,

    /// Override the server root URL (hidden; parsed for parity, ignored —
    /// there is no server-backed command surface in this build).
    #[arg(long = "server-root-url", global = true, hide = true, env = "WARP_SERVER_ROOT_URL")]
    pub server_root_url: Option<String>,

    /// Override the websocket server URL (hidden; parsed and ignored).
    #[arg(long = "ws-server-url", global = true, hide = true, env = "WARP_WS_SERVER_URL")]
    pub ws_server_url: Option<String>,

    /// Override the session sharing server URL (hidden; parsed and ignored).
    #[arg(
        long = "session-sharing-server-url",
        global = true,
        hide = true,
        env = "WARP_SESSION_SHARING_SERVER_URL"
    )]
    pub session_sharing_server_url: Option<String>,

    #[command(subcommand)]
    pub command: Option<WarpCommand>,

    #[clap(flatten)]
    pub app: AppArgs,
}

impl WarpArgs {
    pub fn from_env() -> Self {
        let command = Self::clap_command();
        command
            .try_get_matches()
            .and_then(|matches| Self::from_arg_matches(&matches))
            .unwrap_or_else(|err| err.exit())
    }

    pub fn clap_command() -> clap::Command {
        let bin_name = binary_name().unwrap_or_else(|| "warp".to_owned());
        <WarpArgs as CommandFactory>::command()
            .version(version_string())
            .bin_name(bin_name.clone())
            .after_help(format!(
                "Examples:\n\n  $ {bin_name} --warpctrl instance list\n\n  $ {bin_name} --warpctrl tab create\n  $ {bin_name} completions bash\n\nLearn more:\n* Use {bin_name} help to learn more about each command\n* Read the documentation at https://docs.warp.dev/reference/cli\n"
            ))
    }
}

/// Warp may spawn several worker processes - mostly servers that support the
/// main application. They are hidden and require the GUI app; this binary
/// parses them for parity and exits with an explanatory error.
#[derive(Debug, Clone, Subcommand)]
pub enum WorkerCommand {
    /// Run the terminal server.
    #[clap(hide = true)]
    #[cfg(unix)]
    TerminalServer(TerminalServerArgs),

    /// Run the minidump server.
    #[clap(hide = true)]
    MinidumpServer {
        /// Socket name for the minidump server.
        socket_name: PathBuf,
    },

    /// Run the remote development server proxy over SSH stdio.
    #[clap(hide = true)]
    RemoteServerProxy(RemoteServerIdentityArgs),

    /// Run the long-lived remote development server daemon.
    #[clap(hide = true)]
    RemoteServerDaemon(RemoteServerIdentityArgs),

    /// Connect an Agent Client Protocol agent's stdin/stdout to the loopback
    /// socket the agent driver is listening on.
    #[clap(hide = true)]
    AcpBridge {
        /// File with the address, token, and agent command line.
        #[clap(long = "launch-file")]
        launch_file: PathBuf,
    },

    /// Serve computer-use tools to an external agent harness over MCP.
    #[clap(hide = true)]
    ComputerUseMcp(ComputerUseMcpArgs),

    /// Run a headless ripgrep search worker.
    #[clap(hide = true)]
    RipgrepSearch {
        #[clap(flatten)]
        parent: ParentOpts,
        #[clap(long = "ignore-case")]
        ignore_case: bool,
        #[clap(long = "multiline")]
        multiline: bool,
        /// Search pattern.
        pattern: String,
        /// Paths to search.
        paths: Vec<PathBuf>,
    },
}

#[cfg(not(windows))]
#[derive(Debug, Clone, Default, Args)]
pub struct TerminalServerArgs {
    #[clap(flatten)]
    pub parent: ParentOpts,
}

/// Hidden worker args scoping remote-server sockets by Warp identity.
#[derive(Debug, Clone, Default, Args)]
pub struct RemoteServerIdentityArgs {
    /// Non-secret identity partition key for the remote-server daemon.
    #[arg(long = "identity-key", hide = true)]
    pub identity_key: String,
}

/// Options for serving computer-use tools over MCP (parsed for parity).
#[derive(Debug, Clone, Args)]
pub struct ComputerUseMcpArgs {
    /// The model family driving the server.
    #[arg(long, value_enum, default_value_t = ComputerUseModelFamily::Anthropic)]
    pub model_family: ComputerUseModelFamily,

    /// Overrides the maximum length of a screenshot's longer edge, in pixels.
    #[arg(long)]
    pub max_long_edge_px: Option<u32>,

    /// Overrides the maximum number of pixels in a screenshot.
    #[arg(long)]
    pub max_total_px: Option<u32>,

    /// How long to wait after an action before capturing its screenshot, in milliseconds.
    #[arg(long, default_value_t = 500)]
    pub settle_ms: u64,

    /// The Oz run to attach recordings/screenshots to (unused; no Oz here).
    #[arg(long)]
    pub run_id: Option<String>,

    /// Where to save screen recordings that aren't attached to an Oz run.
    #[arg(long)]
    pub recordings_dir: Option<PathBuf>,

    /// Disables the screen recording tools.
    #[arg(long)]
    pub no_recording: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ComputerUseModelFamily {
    #[default]
    Anthropic,
    #[value(name = "openai")]
    OpenAi,
}

/// Subcommands of the Warp binary's CLI surface (Oz command tree removed).
#[derive(Debug, Clone, Subcommand)]
pub enum WarpCommand {
    #[clap(flatten)]
    Worker(WorkerCommand),

    /// Generate shell completions for your shell to stdout.
    ///
    ///
    /// For bash, add the following to ~/.bashrc:
    ///     source <(path/to/warp completions bash)
    ///
    /// For zsh, add the following to ~/.zshrc:
    ///     source <(path/to/warp completions zsh)
    ///
    /// For fish, add the following to ~/.config/fish/config.fish:
    ///     path/to/warp completions fish | source
    ///
    /// For Powershell, add the following to $PROFILE:
    ///     path\to\warp | Out-String | Invoke-Expression
    ///
    /// If no shell is provided, this defaults to the shell that Warp was run from.
    #[command(verbatim_doc_comment)]
    Completions {
        /// Shell to generate completions for.
        #[arg(value_enum)]
        shell: Option<Shell>,
    },

    /// Print debugging information and exit.
    #[clap(long_flag = "dump-debug-info")]
    DumpDebugInfo,

    /// Print the JSON schema for the current Warp channel's settings and exit.
    DumpSettingsSchema {
        /// Write the schema to this path instead of standard output.
        output_path: Option<PathBuf>,
    },

    /// Print telemetry events in production and exit.
    #[clap(long_flag = "print-telemetry-events", hide = true)]
    PrintTelemetryEvents,

    /// Launch a simple interactive terminal menu.
    Ui,

    /// Launch the nano terminal environment (fullscreen TUI: one shell + agent view).
    ///
    /// Keys inside: the bottom prompt box starts focused (just type; Enter
    /// sends to the OpenCode CLI backend, streamed live into the agent
    /// view; prefix `!` runs in the shell), Esc toggles prompt/shell
    /// typing, Ctrl+D exits, mouse wheel / PgUp / PgDn scroll (shell
    /// scrollback or transcript), F2 toggles the agent / shell view.
    /// There are no tabs.
    Term,
}

/// Returns whether an argument requests one of Warp's hidden worker modes
/// (kept for parity with upstream `warp_cli::is_worker_invocation`).
pub fn is_worker_invocation(arg: &str) -> bool {
    let command = WorkerCommand::augment_subcommands(clap::Command::new("worker"));
    command.find_subcommand(arg).is_some()
        || arg.strip_prefix("--").is_some_and(|long_flag| {
            command
                .get_subcommands()
                .any(|subcommand| subcommand.get_long_flag() == Some(long_flag))
        })
}

fn run_worker_command(worker: &WorkerCommand) -> u8 {
    let name = match worker {
        #[cfg(unix)]
        WorkerCommand::TerminalServer(_) => "terminal-server",
        WorkerCommand::MinidumpServer { .. } => "minidump-server",
        WorkerCommand::RemoteServerProxy(_) => "remote-server-proxy",
        WorkerCommand::RemoteServerDaemon(_) => "remote-server-daemon",
        WorkerCommand::AcpBridge { .. } => "acp-bridge",
        WorkerCommand::ComputerUseMcp(_) => "computer-use-mcp",
        WorkerCommand::RipgrepSearch { .. } => "ripgrep-search",
    };
    eprintln!(
        "error: the '{name}' worker is part of the Warp GUI app and is not included in warp-nano (CLI only)"
    );
    1
}

// --------------------------------------------------------------- dump cmds

fn dump_debug_info() -> u8 {
    println!("Warp version: Some({:?})", version_string());

    #[cfg(not(windows))]
    {
        match std::process::Command::new("uname").arg("-a").output() {
            Ok(out) if out.status.success() => {
                println!("uname(1) output: {}", String::from_utf8_lossy(&out.stdout).trim_end());
            }
            Ok(out) => {
                println!(
                    "uname(1) output: <failed with {}: {}>",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Err(e) => println!("uname(1) output: <unavailable: {e}>"),
        }
    }

    println!("binary: {}", binary_name().unwrap_or_else(|| "warp".into()));
    println!("channel: {}", channel());
    println!("target_os: {}", std::env::consts::OS);
    println!("target_arch: {}", std::env::consts::ARCH);
    println!("note: warp-nano is the CLI-only build; GUI/GPU/windowing details are not available");
    0
}

fn dump_settings_schema(output_path: Option<&Path>) -> u8 {
    // Upstream dumps the app's settings registry schema. The nano CLI has no
    // settings registry, so the schema is an empty object schema.
    let schema = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Warp settings",
        "type": "object",
        "properties": {}
    });
    let text = match serde_json::to_string_pretty(&schema) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: failed to serialize settings schema: {e}");
            return 1;
        }
    };
    match output_path {
        Some(path) => match std::fs::write(path, format!("{text}\n")) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: failed to write settings schema to {}: {e}", path.display());
                1
            }
        },
        None => {
            println!("{text}");
            0
        }
    }
}

fn generate_completions_to_stdout(shell: Option<Shell>) -> u8 {
    let shell = match shell.or_else(Shell::from_env) {
        Some(s) => s,
        None => {
            eprintln!("error: Could not determine shell from environment. Please provide a shell argument.");
            return 1;
        }
    };
    let mut cmd = WarpArgs::clap_command();
    let bin_name = binary_name().unwrap_or_else(|| "warp".to_owned());
    generate(shell, &mut cmd, bin_name, &mut std::io::stdout());
    0
}

// ------------------------------------------------------------------ helpers

/// The name that this binary was invoked as.
pub fn binary_name() -> Option<String> {
    let arg0 = std::env::args().next()?;
    Path::new(&arg0).file_name()?.to_str().map(|s| s.to_owned())
}

/// The version string shown for `--version` / `-V`.
/// Sourced from `GIT_RELEASE_TAG` at build time when set (upstream does the
/// same via ChannelState), else this crate's version. Upstream's fallback
/// for untagged builds is `<unknown>`; nano uses the crate version instead.
pub fn version_string() -> &'static str {
    option_env!("GIT_RELEASE_TAG").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// Warp channel for discovery filtering. Upstream channelizes the binary;
/// nano resolves from `$WARP_CHANNEL`, then argv0 (`warpctrl-preview`,
/// `warp-stable`, ...), defaulting to `warp-oss`. Records are channel
/// scoped: a `stable` Warp app is only visible with `WARP_CHANNEL=stable`.
pub fn channel() -> String {
    if let Ok(raw) = std::env::var("WARP_CHANNEL") {
        let c = raw.trim().to_ascii_lowercase();
        if !c.is_empty() {
            return if c == "oss" { "warp-oss".to_owned() } else { c };
        }
    }
    let argv0 = binary_name().unwrap_or_default().to_ascii_lowercase();
    for (needle, channel) in [
        ("preview", "preview"),
        ("stable", "stable"),
        ("dev", "dev"),
        ("local", "local"),
        ("oss", "warp-oss"),
    ] {
        if argv0.contains(needle) {
            return channel.to_owned();
        }
    }
    "warp-oss".to_owned()
}

/// Oz cloud-agent subcommand names (including the `task`/`memory-stores`
/// aliases), excluded from this build. See the crate-level docs.
const OZ_SUBCOMMANDS: &[&str] = &[
    "agent",
    "environment",
    "environment-checkout",
    "mcp",
    "run",
    "task",
    "model",
    "memory-store",
    "memory-stores",
    "memory",
    "login",
    "logout",
    "whoami",
    "provider",
    "integration",
    "schedule",
    "secret",
    "federate",
    "harness-support",
    "artifact",
    "api-key",
    "runner",
];

/// Finds the first positional argument if it names an Oz subcommand.
/// Global flags (and their values) before it are skipped, mirroring how
/// clap would surface the subcommand position.
fn first_oz_subcommand() -> Option<String> {
    const VALUE_FLAGS: &[&str] = &[
        "--api-key",
        "--output-format",
        "--server-root-url",
        "--ws-server-url",
        "--session-sharing-server-url",
    ];
    let mut args = std::env::args_os();
    let _ = args.next(); // argv0
    let mut iter = args.peekable();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else { return None };
        if text == "--" {
            return None;
        }
        if let Some(flag) = text.strip_prefix('-') {
            let flag = format!("--{flag}");
            if !text.contains('=') && VALUE_FLAGS.contains(&flag.as_str()) {
                let _ = iter.next(); // consume the flag's value
            }
            continue;
        }
        return OZ_SUBCOMMANDS
            .contains(&text)
            .then(|| text.to_owned());
    }
    None
}

// ------------------------------------------------------------ interactive UI

/// Maps a menu choice to a warpctrl argv (argv0 first). `None` = invalid.
fn ui_command(choice: &str) -> Option<Vec<&'static str>> {
    match choice {
        "1" => Some(vec!["warpctrl", "instance", "list"]),
        "2" => Some(vec!["warpctrl", "app", "ping"]),
        "3" => Some(vec!["warpctrl", "app", "version"]),
        "4" => Some(vec!["warpctrl", "tab", "list"]),
        "5" => Some(vec!["warpctrl", "tab", "create"]),
        "6" => Some(vec!["warpctrl", "action", "list"]),
        _ => None,
    }
}

/// Truecolor segment helpers for `warp ui` on a TTY (OG Warp theme).
fn ui_fg(c: theme::Rgb) -> String {
    format!("\u{1b}[38;2;{};{};{}m", c.0, c.1, c.2)
}

fn ui_bg(c: theme::Rgb) -> String {
    format!("\u{1b}[48;2;{};{};{}m", c.0, c.1, c.2)
}

const UI_RESET: &str = "\u{1b}[0m";
const UI_BOLD: &str = "\u{1b}[1m";

/// One full-width OG tab-strip bar line (surface_1 background) for `warp ui`.
fn ui_bar(text: &str, fg: theme::Rgb, width: usize) -> String {
    let shown: String = text.chars().take(width).collect();
    let pad = width.saturating_sub(shown.chars().count());
    format!(
        "{}{UI_BOLD}{}{}{}{UI_RESET}",
        ui_bg(theme::SURFACE_1),
        ui_fg(fg),
        shown,
        " ".repeat(pad),
    )
}

/// Simple interactive terminal menu over the warpctrl actions. This is a
/// text UI in the same terminal window (no separate screen/GUI): it loops
/// prompt -> action -> output until you choose Exit or close input (EOF).
/// On a TTY it is dressed in the OG Warp Dark theme (`crate::theme`):
/// surface_1 header strip, white title, accent menu numbers. Piped output
/// stays byte-for-byte plain.
fn run_ui() -> u8 {
    use std::io::{BufRead as _, IsTerminal as _, Write as _};

    let styled = std::io::stdout().is_terminal();
    let width = crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(80)
        .max(20);
    const MENU: [(&str, &str); 8] = [
        ("1", "List instances"),
        ("2", "App ping"),
        ("3", "App version"),
        ("4", "Tab list"),
        ("5", "Tab create"),
        ("6", "Action list"),
        ("7", "Open terminal UI (fullscreen)"),
        ("0", "Exit"),
    ];

    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    if styled {
        println!("{}", ui_bar(" warp-nano interactive UI", theme::FG, width));
        println!(
            "{}",
            ui_bar(
                " Controls a running Warp app. Type a number, then press Enter. 0 or q quits.",
                theme::TEXT_SUB,
                width,
            )
        );
    } else {
        println!("warp-nano interactive UI");
        println!("Controls a running Warp app. Type a number, then press Enter. 0 or q quits.");
    }
    loop {
        println!();
        if styled {
            for (n, label) in MENU {
                println!(
                    "  {}{UI_BOLD}{}{UI_RESET}  {}{}{UI_RESET}",
                    ui_fg(theme::ACCENT),
                    n,
                    ui_fg(theme::FG),
                    label,
                );
            }
            print!("{}{UI_BOLD}Select:{UI_RESET} ", ui_fg(theme::ACCENT));
        } else {
            for (n, label) in MENU {
                println!("{n}) {label}");
            }
            print!("Select: ");
        }
        let _ = std::io::stdout().flush();

        let Some(Ok(choice)) = lines.next() else { break };
        let choice = choice.trim();
        if choice == "0" || choice.eq_ignore_ascii_case("q") {
            break;
        }
        if choice == "7" {
            let _ = term::run();
            continue;
        }
        match ui_command(choice) {
            Some(parts) => {
                let argv: Vec<std::ffi::OsString> =
                    parts.iter().map(std::ffi::OsString::from).collect();
                match ControlArgs::try_parse_from(argv, "warpctrl") {
                    Ok(args) => {
                        let _ = control::run(args, &channel());
                    }
                    Err(err) => {
                        let _ = err.print();
                    }
                }
            }
            None => println!("Invalid choice: {choice}"),
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_bar_uses_og_surface_1_strip() {
        let bar = ui_bar(" warp-nano interactive UI", theme::FG, 40);
        assert!(bar.contains("\u{1b}[48;2;17;17;17m"), "surface_1 bg: {bar:?}");
        assert!(bar.contains("\u{1b}[38;2;255;255;255m"), "og fg: {bar:?}");
        assert!(bar.ends_with("\u{1b}[0m"), "reset at end: {bar:?}");
        // Visible width is exactly the requested terminal width.
        let visible = bar.replace("\u{1b}[48;2;17;17;17m", "").replace("\u{1b}[38;2;255;255;255m", "").replace("\u{1b}[1m", "").replace("\u{1b}[0m", "");
        assert_eq!(visible.chars().count(), 40);
        assert_eq!(ui_fg(theme::ACCENT), "\u{1b}[38;2;25;170;216m");
    }

    #[test]
    fn ui_menu_mapping() {
        assert_eq!(ui_command("1").unwrap(), vec!["warpctrl", "instance", "list"]);
        assert_eq!(ui_command("5").unwrap(), vec!["warpctrl", "tab", "create"]);
        assert!(ui_command("0").is_none());
        assert!(ui_command("x").is_none());
        assert!(ui_command("").is_none());
    }
}
