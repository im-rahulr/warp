//! Nano terminal environment (`warp term`): a fullscreen text UI over real
//! shell PTYs, in the spirit of Warp's terminal (and its TUI mode).
//!
//! Selected behaviors:
//! - Full-screen alternate-screen TUI with a VT grid rendered from each
//!   shell's PTY output (ANSI colors/attributes preserved per cell run),
//!   Warp-like dark theme, pill tabs, and command-block accent bars
//!   (heuristic prompt detection: green = finished block, blue = running).
//! - Tabs: each tab is its own shell process (ConPTY on Windows, forkpty
//!   on Unix). `Ctrl+T` new tab, `Ctrl+W` close, `Alt+1..9` switch.
//! - Agent pane: `F2` toggles a second shell pane (right side) for running
//!   external CLI agents (`opencode`, `claude`, `codex`, …) interactively.
//! - Keystrokes go straight to the focused shell; the shell does its own
//!   line editing. Resize propagates to PTYs and VT parsers.
//!
//! Deliberate nano cuts vs Warp: text-grid rendering (no GPU), no block
//! parsing (the shell prompt is whatever the shell prints), no split
//! panes beyond the agent pane, no mouse, no Warp account/server features.

use std::io::{BufRead as _, Read as _, Write};
use std::num::NonZeroU16;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::Duration;

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    queue,
    style::{
        Attribute, Color as CtColor, Print, ResetColor, SetAttribute, SetBackgroundColor,
        SetForegroundColor,
    },
    terminal,
};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use vt100::{Color as VtColor, Parser, Screen};

type Bytes = Vec<u8>;
type OutputChannel = (Sender<(u64, Bytes)>, Receiver<(u64, Bytes)>);

// -------------------------------------------------------------------- tabs

struct ShellTab {
    id: u64,
    title: String,
    master: Box<dyn MasterPty>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child>,
    parser: Parser,
}

impl ShellTab {
    fn spawn(id: u64, cols: u16, rows: u16, tx: &Sender<(u64, Bytes)>) -> Result<Self, String> {
        let pair = native_pty_system()
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| format!("failed to open PTY: {e}"))?;

        let mut child = None;
        let mut last_err = String::new();
        for prog in shell_candidates() {
            match pair.slave.spawn_command(CommandBuilder::new(prog)) {
                Ok(c) => {
                    child = Some(c);
                    break;
                }
                Err(e) => last_err = format!("{prog}: {e}"),
            }
        }
        let child = child.ok_or_else(|| format!("failed to start a shell ({last_err})"))?;

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("failed to clone PTY reader: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("failed to take PTY writer: {e}"))?;

        let tx_reader = tx.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx_reader.send((id, buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Self {
            id,
            title: shell_title(),
            master: pair.master,
            writer,
            child,
            parser: Parser::new(
                NonZeroU16::new(rows.max(1)).unwrap(),
                NonZeroU16::new(cols.max(1)).unwrap(),
                1000,
            ),
        })
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        self.parser.set_size(
            NonZeroU16::new(rows.max(1)).unwrap(),
            NonZeroU16::new(cols.max(1)).unwrap(),
        );
    }

    fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

#[cfg(windows)]
fn shell_candidates() -> Vec<&'static str> {
    vec!["pwsh.exe", "powershell.exe", "cmd.exe"]
}

#[cfg(not(windows))]
fn shell_candidates() -> Vec<String> {
    match std::env::var("SHELL") {
        Ok(s) if !s.is_empty() => vec![s, "/bin/sh".to_owned()],
        _ => vec!["/bin/sh".to_owned()],
    }
}

fn shell_title() -> String {
    #[cfg(windows)]
    {
        "PowerShell".to_owned()
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| s.rsplit('/').next().map(str::to_owned))
            .unwrap_or_else(|| "sh".to_owned())
    }
}

// -------------------------------------------------------------------- layout

/// (left pane width, agent pane width) for a terminal of `cols` columns.
/// The agent pane (when shown) gets the right third after a 1-col separator.
fn content_layout(cols: u16, agent: bool) -> (u16, u16) {
    if !agent || cols < 30 {
        return (cols, 0);
    }
    let left = ((cols as u32 * 2) / 3) as u16;
    let left = left.clamp(20, cols.saturating_sub(11));
    (left, cols - left - 1)
}

fn header_height() -> u16 {
    1
}
fn footer_height() -> u16 {
    1
}
fn prompt_height() -> u16 {
    3 // bordered prompt box: top border / input / bottom border
}

fn content_rows(rows: u16) -> u16 {
    rows.saturating_sub(header_height() + prompt_height() + footer_height()).max(1)
}

// Warp-like theme (approximated truecolor values) + command-block gutter.
const THEME_BG: (u8, u8, u8) = (18, 18, 23);
const THEME_FG: (u8, u8, u8) = (210, 215, 225);
const THEME_DIM: (u8, u8, u8) = (128, 134, 150);
const TAB_ACTIVE_BG: (u8, u8, u8) = (38, 42, 52);
const BAR_BG: (u8, u8, u8) = (24, 24, 30);
const BLOCK_DONE: (u8, u8, u8) = (63, 185, 133);
const BLOCK_RUNNING: (u8, u8, u8) = (88, 166, 255);
const BLOCK_IDLE: (u8, u8, u8) = (58, 63, 78);
/// Columns reserved inside each pane for the block accent bar + gap.
const BLOCK_GUTTER: u16 = 2;

fn rgb(c: (u8, u8, u8)) -> CtColor {
    let (r, g, b) = c;
    CtColor::Rgb { r, g, b }
}

/// PTY/VT width for a pane of `pane_w` columns (minus the block gutter).
fn term_width(pane_w: u16) -> u16 {
    pane_w.saturating_sub(BLOCK_GUTTER).max(1)
}

/// Column where the typed command starts on a prompt line, if this line
/// looks like a shell prompt (PowerShell `PS …>`, Unix `$`/`%`/`#` prompts).
fn prompt_command_col(line: &str) -> Option<usize> {
    if line.starts_with("PS ") {
        if let Some(pos) = line.find("> ") {
            return Some(pos + 2);
        }
    }
    for (i, ch) in line.char_indices() {
        if matches!(ch, '$' | '%' | '#') {
            let after = &line[i + ch.len_utf8()..];
            if after.starts_with(' ') {
                let pre = &line[..i];
                if i == 0
                    || pre.contains('@')
                    || pre.contains(':')
                    || pre.contains('~')
                    || pre.contains('\\')
                    || pre.contains('/')
                {
                    return Some(i + 2);
                }
            }
        }
    }
    None
}

fn is_prompt_start(line: &str) -> bool {
    prompt_command_col(line).is_some()
}

fn line_text(screen: &Screen, row: u16, width: u16) -> String {
    let mut s = String::new();
    for col in 0..width {
        if let Some(cell) = screen.cell(row, col) {
            if cell.has_contents() {
                let contents = cell.contents();
                if !contents.is_empty() {
                    s.push_str(contents);
                }
            } else {
                s.push(' ');
            }
        } else {
            s.push(' ');
        }
    }
    s
}

// ------------------------------------------------------------------ encoding

/// Encodes a key event as the byte sequence a shell expects on its PTY.
fn encode_key(key: &KeyEvent) -> Option<Bytes> {
    let mods = key.modifiers;
    match key.code {
        KeyCode::Char(c) => {
            if mods.contains(KeyModifiers::CONTROL) {
                let lower = c.to_ascii_lowercase();
                if lower.is_ascii_alphabetic() {
                    // Ctrl-A..Z -> 0x01..0x1A (Ctrl-C=ETX, Ctrl-M=CR, …).
                    return Some(vec![lower as u8 & 0x1f]);
                }
                match lower {
                    '[' => Some(vec![0x1b]),
                    ']' => Some(vec![0x1d]),
                    '\\' => Some(vec![0x1c]),
                    _ => None,
                }
            } else if mods.contains(KeyModifiers::ALT) {
                let mut b = vec![0x1b];
                b.extend_from_slice(c.to_string().as_bytes());
                Some(b)
            } else {
                Some(c.to_string().into_bytes())
            }
        }
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Backspace => Some(vec![0x7f]),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Left => Some(b"\x1b[D".to_vec()),
        KeyCode::Right => Some(b"\x1b[C".to_vec()),
        KeyCode::Up => Some(b"\x1b[A".to_vec()),
        KeyCode::Down => Some(b"\x1b[B".to_vec()),
        KeyCode::Home => Some(b"\x1b[H".to_vec()),
        KeyCode::End => Some(b"\x1b[F".to_vec()),
        KeyCode::Delete => Some(b"\x1b[3~".to_vec()),
        KeyCode::Insert => Some(b"\x1b[2~".to_vec()),
        KeyCode::PageUp => Some(b"\x1b[5~".to_vec()),
        KeyCode::PageDown => Some(b"\x1b[6~".to_vec()),
        KeyCode::F(n) => Some(match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            n => format!("\x1b[{n}~").into_bytes(),
        }),
        _ => None,
    }
}

fn is_ctrl(key: &KeyEvent, c: char) -> bool {
    matches!(key.code, KeyCode::Char(x) if x.eq_ignore_ascii_case(&c))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
}

// ---------------------------------------------------------------------- app

struct App {
    tabs: Vec<ShellTab>,
    active: usize,
    agent: Option<ShellTab>,
    agent_focus: bool,
    /// Bottom prompt-box buffer (Warp Agent CLI-like agent input).
    prompt: String,
    prompt_focus: bool,
    /// Status-line values, computed once at startup.
    agent_label: String,
    status_cwd: String,
    status_branch: String,
    /// Welcome overlay lines drawn over blank rows of the main pane.
    home_lines: Vec<OverlayLine>,
    /// OpenCode backend chat state (right pane transcript).
    chat_active: bool,
    chat_visible: bool,
    chat_lines: Vec<ChatLine>,
    chat_scroll: usize,
    backend_busy: bool,
    opencode_session: Option<String>,
    chat_tx: Sender<ChatEvent>,
    chat_rx: Receiver<ChatEvent>,
    rx: Receiver<(u64, Bytes)>,
    next_id: u64,
}

/// One line of the welcome/info overlay (styled by kind when drawn).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayLine {
    pub text: String,
    pub kind: OverlayKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    Title,
    Dim,
    Bold,
    Ok,
}

fn user_name() -> Option<String> {
    std::env::var("USERNAME").ok().filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USER").ok().filter(|s| !s.is_empty()))
}

fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
}

/// `~/Documents/...` rendering of the current directory.
pub fn short_cwd() -> String {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if let Some(home) = home_dir() {
        if let Ok(rest) = cwd.strip_prefix(&home) {
            let rest = rest.to_string_lossy().replace('\\', "/");
            return if rest.is_empty() { "~".to_owned() } else { format!("~/{rest}") };
        }
    }
    cwd.to_string_lossy().replace('\\', "/")
}

fn git_branch() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "-".to_owned())
}

/// Counts immediate subdirs of `root` that contain a `SKILL.md`.
fn count_skills_in(root: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else { return 0 };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.path().join("SKILL.md").is_file())
        .count()
}

fn count_skills(cwd: &std::path::Path) -> usize {
    let mut roots = vec![cwd.join(".agents").join("skills")];
    if let Some(home) = home_dir() {
        roots.push(home.join(".config").join("opencode").join("skills"));
        roots.push(home.join(".claude").join("skills"));
        roots.push(home.join(".agents").join("skills"));
    }
    roots.iter().map(|r| count_skills_in(r)).sum()
}

fn mcp_status(cwd: &std::path::Path, home: Option<&std::path::Path>) -> (String, bool) {
    let mut candidates = vec![cwd.join(".mcp.json")];
    if let Some(home) = home {
        candidates.push(home.join(".warp_cli-local").join(".mcp.json"));
        candidates.push(home.join(".config").join("opencode").join("opencode.json"));
    }
    for c in &candidates {
        if c.is_file() {
            return (shorten_path(c, home), true);
        }
    }
    (shorten_path(&candidates[1.min(candidates.len() - 1)], home), false)
}

fn shorten_path(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    if let Some(home) = home {
        if let Ok(rest) = path.strip_prefix(home) {
            let rest = rest.to_string_lossy().replace('\\', "/");
            return format!("~/{rest}");
        }
    }
    path.to_string_lossy().replace('\\', "/")
}

fn home_lines_from(
    cwd: &std::path::Path,
    home: Option<&std::path::Path>,
    user: Option<&str>,
    agents_md: bool,
    skills: usize,
    mcp: (String, bool),
) -> Vec<OverlayLine> {
    fn line(text: impl Into<String>, kind: OverlayKind) -> OverlayLine {
        OverlayLine { text: text.into(), kind }
    }
    let signed_in = match user {
        Some(u) => format!("Signed in as {u} · local"),
        None => "local · no sign-in needed".to_owned(),
    };
    let mut v = vec![
        line("warp-nano", OverlayKind::Title),
        line("dev build", OverlayKind::Dim),
        line(signed_in, OverlayKind::Dim),
        line("", OverlayKind::Dim),
        line(shorten_path(cwd, home), OverlayKind::Bold),
    ];
    if agents_md {
        v.push(line("✓ AGENTS.md loaded", OverlayKind::Ok));
    } else {
        v.push(line("○ AGENTS.md not found", OverlayKind::Dim));
    }
    if skills > 0 {
        v.push(line(format!("✓ {skills} skills discovered"), OverlayKind::Ok));
    } else {
        v.push(line("○ 0 skills discovered", OverlayKind::Dim));
    }
    v.push(line("", OverlayKind::Dim));
    v.push(line("MCP", OverlayKind::Bold));
    v.push(line(mcp.0.clone(), OverlayKind::Dim));
    if mcp.1 {
        v.push(line("Configured · /mcp", OverlayKind::Ok));
    } else {
        v.push(line("Not configured · /mcp", OverlayKind::Dim));
    }
    v
}

fn build_home_lines() -> Vec<OverlayLine> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let home = home_dir();
    home_lines_from(
        &cwd,
        home.as_deref(),
        user_name().as_deref(),
        cwd.join("AGENTS.md").is_file(),
        count_skills(&cwd),
        mcp_status(&cwd, home.as_deref()),
    )
}

/// Decorative ASCII panel drawn over blank rows (right of the info block),
/// in the spirit of the Warp Agent CLI welcome art.
const HOME_ART: &[&str] = &[
    "          *",
    "  +----------------------+",
    "  | .    .     +     .   |",
    "  |   .   *       _  .   |",
    "  | +     ____      .    |",
    "  |      |_|_|  .   *    |",
    "  |  .   |_|_|______.    |",
    "  | *     .   +    .     |",
    "  |    .  *    .         |",
    "  +----------------------+",
    "             +       *",
];

/// Where a submitted prompt-bar line goes.
#[derive(Debug, PartialEq, Eq)]
enum PromptDest {
    /// `!command` — run in the active shell tab.
    Shell(String),
    /// Plain text — send to the agent pane (starts it on first use).
    Agent(String),
}

/// One logical line of the agent chat transcript (right pane).
#[derive(Debug, Clone, PartialEq)]
enum ChatLine {
    User(String),
    Assistant(String),
    System(String),
}

/// Events streamed from the OpenCode backend worker thread.
#[derive(Debug, Clone, PartialEq)]
enum ChatEvent {
    Text(String),
    Tool(String),
    System(String),
    Session(String),
    Done { ok: bool, msg: String },
}

/// Parses one `opencode run --format json` NDJSON line into chat events.
/// Verified against opencode v2.4.5 output shapes.
fn parse_opencode_events(line: &str) -> Vec<ChatEvent> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(sid) = v.get("sessionID").and_then(|x| x.as_str()) {
        out.push(ChatEvent::Session(sid.to_owned()));
    }
    match v.get("type").and_then(|x| x.as_str()) {
        Some("text") => {
            if let Some(t) = v.pointer("/part/text").and_then(|x| x.as_str()) {
                out.push(ChatEvent::Text(t.to_owned()));
            }
        }
        Some("tool_use") => {
            let name = v.pointer("/part/tool").and_then(|x| x.as_str()).unwrap_or("tool");
            out.push(ChatEvent::Tool(name.to_owned()));
        }
        Some("error") => {
            let msg = v
                .pointer("/error/data/message")
                .or_else(|| v.pointer("/error/message"))
                .and_then(|x| x.as_str())
                .unwrap_or("opencode error");
            out.push(ChatEvent::System(format!("error: {msg}")));
        }
        _ => {}
    }
    out
}

/// Runs one OpenCode turn (`opencode run --format json …`) on a thread and
/// streams parsed events back. Session is resumed when known, so the
/// conversation continues across prompt-box messages. Backend binary and
/// model are overridable via `WARP_NANO_OPENCODE_BIN` / `WARP_NANO_MODEL`.
fn spawn_opencode_turn(
    text: String,
    session: Option<String>,
    cwd: std::path::PathBuf,
    tx: Sender<ChatEvent>,
) {
    thread::spawn(move || {
        let bin = std::env::var("WARP_NANO_OPENCODE_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "opencode".to_owned());
        let mut args: Vec<String> = vec!["run".into(), "--format".into(), "json".into()];
        if let Some(s) = &session {
            args.push("--session".into());
            args.push(s.clone());
        }
        if let Ok(m) = std::env::var("WARP_NANO_MODEL") {
            if !m.trim().is_empty() {
                args.push("--model".into());
                args.push(m);
            }
        }
        args.push(text);
        let mut child = match std::process::Command::new(&bin)
            .args(&args)
            .current_dir(&cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(ChatEvent::System(format!(
                    "failed to start {bin}: {e} — is OpenCode installed and on PATH?"
                )));
                let _ = tx.send(ChatEvent::Done { ok: false, msg: String::new() });
                return;
            }
        };
        let stderr_handle = child.stderr.take().map(|mut se| {
            thread::spawn(move || {
                let mut s = String::new();
                let _ = se.read_to_string(&mut s);
                s
            })
        });
        let stdout = child.stdout.take().expect("stdout piped");
        let reader = std::io::BufReader::new(stdout);
        let mut sent_session = false;
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if serde_json::from_str::<serde_json::Value>(&line).is_err() {
                let t = line.trim();
                if !t.is_empty() {
                    let _ = tx.send(ChatEvent::Text(t.to_owned()));
                }
                continue;
            }
            for ev in parse_opencode_events(&line) {
                match ev {
                    ChatEvent::Session(id) => {
                        if !sent_session {
                            sent_session = true;
                            let _ = tx.send(ChatEvent::Session(id));
                        }
                    }
                    other => {
                        let _ = tx.send(other);
                    }
                }
            }
        }
        let status = child.wait();
        let stderr_text = stderr_handle
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        let ok = matches!(&status, Ok(s) if s.success());
        let msg = if ok {
            String::new()
        } else {
            let tail: String = stderr_text.trim().chars().rev().take(400).collect::<String>()
                .chars().rev().collect();
            if tail.is_empty() {
                match &status {
                    Ok(s) => format!("opencode exited ({s})"),
                    Err(e) => format!("opencode wait failed: {e}"),
                }
            } else {
                tail
            }
        };
        let _ = tx.send(ChatEvent::Done { ok, msg });
    });
}

fn classify_prompt(line: &str) -> Option<PromptDest> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    if let Some(cmd) = line.strip_prefix('!') {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            None
        } else {
            Some(PromptDest::Shell(cmd.to_owned()))
        }
    } else {
        Some(PromptDest::Agent(line.to_owned()))
    }
}

impl App {
    /// Whether the right pane is shown (agent shell, or active chat).
    fn right_shown(&self) -> bool {
        self.agent.is_some() || (self.chat_active && self.chat_visible)
    }

    fn focused(&self) -> Option<&ShellTab> {
        if self.agent_focus {
            self.agent.as_ref()
        } else {
            self.tabs.get(self.active)
        }
    }

    fn focused_mut(&mut self) -> Option<&mut ShellTab> {
        if self.agent_focus {
            self.agent.as_mut()
        } else {
            self.tabs.get_mut(self.active)
        }
    }

    fn tab_by_id_mut(&mut self, id: u64) -> Option<&mut ShellTab> {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            return Some(tab);
        }
        self.agent.as_mut().filter(|t| t.id == id)
    }

    fn spawn_tab(&mut self, tx: &Sender<(u64, Bytes)>, title: Option<&str>) -> Result<(), String> {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let (left_w, _) = content_layout(cols, self.right_shown());
        let cols = if self.right_shown() { left_w } else { cols };
        let rows = content_rows(rows);
        let id = self.next_id;
        self.next_id += 1;
        let mut tab = ShellTab::spawn(id, term_width(cols), rows, tx)?;
        if let Some(t) = title {
            tab.title = t.to_owned();
        }
        self.tabs.push(tab);
        Ok(())
    }

    fn spawn_agent(&mut self, tx: &Sender<(u64, Bytes)>) -> Result<(), String> {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let (_, right_w) = content_layout(cols, true);
        let id = self.next_id;
        self.next_id += 1;
        let mut tab = ShellTab::spawn(id, term_width(right_w), content_rows(rows), tx)?;
        tab.title = "agent".to_owned();
        self.agent = Some(tab);
        Ok(())
    }

    /// Submits the prompt-box buffer: `!cmd` runs in the active shell tab,
    /// anything else goes to the OpenCode backend (chat pane, right side).
    fn send_prompt(&mut self) {
        let line = std::mem::take(&mut self.prompt);
        let Some(dest) = classify_prompt(&line) else { return };
        match dest {
            PromptDest::Shell(cmd) => {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    let _ = tab.writer.write_all(cmd.as_bytes());
                    let _ = tab.writer.write_all(b"\r");
                    let _ = tab.writer.flush();
                }
            }
            PromptDest::Agent(text) => self.start_backend_turn(text),
        }
    }

    /// Starts one OpenCode backend turn for a prompt-box message. The
    /// reply streams into the right-hand chat pane; the session is resumed
    /// across turns. One turn at a time.
    fn start_backend_turn(&mut self, text: String) {
        if self.backend_busy {
            self.chat_lines
                .push(ChatLine::System("agent is busy — wait for the reply…".into()));
            return;
        }
        self.chat_active = true;
        self.chat_visible = true;
        self.chat_scroll = 0;
        self.chat_lines.push(ChatLine::User(text.clone()));
        self.backend_busy = true;
        let tx = self.chat_tx.clone();
        let session = self.opencode_session.clone();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        spawn_opencode_turn(text, session, cwd, tx);
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        self.resize_all(cols, rows);
    }

    /// Removes exited shells. Returns true if the app should quit
    /// (the last main tab closed/exited).
    fn reap_exited(&mut self) -> bool {
        let mut i = 0;
        while i < self.tabs.len() {
            if self.tabs[i].exited() {
                self.tabs.remove(i);
                if self.active >= self.tabs.len() && !self.tabs.is_empty() {
                    self.active = self.tabs.len() - 1;
                }
            } else {
                i += 1;
            }
        }
        if let Some(agent) = &mut self.agent {
            if agent.exited() {
                self.agent = None;
                self.agent_focus = false;
            }
        }
        self.tabs.is_empty()
    }

    fn close_focused(&mut self) -> bool {
        if self.agent_focus && self.agent.is_some() {
            self.agent = None;
            self.agent_focus = false;
            return false;
        }
        if self.tabs.len() <= 1 {
            return true; // closing the last tab quits
        }
        self.tabs.remove(self.active);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        false
    }

    fn resize_all(&mut self, cols: u16, rows: u16) {
        let crows = content_rows(rows);
        let (left_w, right_w) = content_layout(cols, self.right_shown());
        for tab in &mut self.tabs {
            tab.resize(term_width(left_w), crows);
        }
        if let Some(agent) = &mut self.agent {
            agent.resize(term_width(right_w), crows);
        }
    }
}

// -------------------------------------------------------------------- entry

/// Runs the fullscreen nano terminal. Returns the process exit code.
pub fn run() -> u8 {
    let (tx, rx): OutputChannel = channel();
    let (chat_tx, chat_rx) = channel::<ChatEvent>();
    let mut app = App {
        tabs: Vec::new(),
        active: 0,
        agent: None,
        agent_focus: false,
        prompt: String::new(),
        prompt_focus: false,
        agent_label: std::env::var("WARP_NANO_AGENT_CMD")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "opencode".to_owned()),
        status_cwd: short_cwd(),
        status_branch: git_branch(),
        home_lines: build_home_lines(),
        chat_active: false,
        chat_visible: true,
        chat_lines: Vec::new(),
        chat_scroll: 0,
        backend_busy: false,
        opencode_session: None,
        chat_tx,
        chat_rx,
        rx,
        next_id: 1,
    };
    if let Err(e) = app.spawn_tab(&tx, None) {
        eprintln!("error: {e}");
        return 1;
    }

    if terminal::enable_raw_mode().is_err() {
        eprintln!("error: failed to enable raw terminal mode (a TTY is required for `warp term`)");
        return 1;
    }
    let mut stdout = std::io::stdout();
    let _ = queue!(stdout, terminal::EnterAlternateScreen, cursor::Hide);
    let _ = stdout.flush();

    let result = run_loop(&mut app, &tx);

    let _ = queue!(stdout, cursor::Show, terminal::LeaveAlternateScreen);
    let _ = stdout.flush();
    let _ = terminal::disable_raw_mode();

    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn run_loop(app: &mut App, tx: &Sender<(u64, Bytes)>) -> Result<(), String> {
    let mut stdout = std::io::stdout();
    draw(app, &mut stdout)?;

    loop {
        // Drain PTY output.
        let mut dirty = false;
        while let Ok((id, bytes)) = app.rx.try_recv() {
            if let Some(tab) = app.tab_by_id_mut(id) {
                tab.parser.process(&bytes);
                dirty = true;
            }
        }

        // Drain OpenCode backend chat events.
        while let Ok(ev) = app.chat_rx.try_recv() {
            match ev {
                ChatEvent::Text(t) => {
                    if matches!(app.chat_lines.last(), Some(ChatLine::Assistant(_))) {
                        if let Some(ChatLine::Assistant(last)) = app.chat_lines.last_mut() {
                            last.push_str(&t);
                        }
                    } else {
                        app.chat_lines.push(ChatLine::Assistant(t));
                    }
                    app.chat_scroll = 0;
                }
                ChatEvent::Tool(name) => {
                    app.chat_lines.push(ChatLine::System(format!("⚙ {name}")));
                }
                ChatEvent::System(s) => {
                    let s = s.trim();
                    if !s.is_empty() {
                        let joined = s.lines().take(3).collect::<Vec<_>>().join(" ");
                        app.chat_lines.push(ChatLine::System(joined));
                    }
                }
                ChatEvent::Session(id) => app.opencode_session = Some(id),
                ChatEvent::Done { ok, msg } => {
                    app.backend_busy = false;
                    if !ok && !msg.trim().is_empty() {
                        app.chat_lines.push(ChatLine::System(msg.trim().to_owned()));
                    }
                }
            }
            dirty = true;
        }

        if app.reap_exited() {
            break;
        }

        if event::poll(Duration::from_millis(30)).map_err(|e| e.to_string())? {
            match event::read().map_err(|e| e.to_string())? {
                Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                    if handle_key(app, tx, &key) {
                        break;
                    }
                    dirty = true;
                }
                Event::Resize(cols, rows) => {
                    app.resize_all(cols, rows);
                    dirty = true;
                }
                _ => {}
            }
        }

        if dirty {
            draw(app, &mut stdout)?;
        }
    }
    Ok(())
}

/// Returns true when the app should quit.
fn handle_key(app: &mut App, tx: &Sender<(u64, Bytes)>, key: &KeyEvent) -> bool {
    // App shortcuts first.
    if is_ctrl(key, 't') {
        app.agent_focus = false;
        app.prompt_focus = false;
        if let Err(e) = app.spawn_tab(tx, None) {
            let _ = tx.send((u64::MAX, format!("\r\n[warp-nano] {e}\r\n").into_bytes()));
        } else {
            app.active = app.tabs.len() - 1;
        }
        return false;
    }
    if is_ctrl(key, 'w') {
        let quit = app.close_focused();
        app.prompt_focus = false;
        return quit;
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        if let KeyCode::Char(c) = key.code {
            if ('1'..='9').contains(&c) {
                let idx = (c as usize) - ('1' as usize);
                if idx < app.tabs.len() {
                    app.active = idx;
                    app.agent_focus = false;
                    app.prompt_focus = false;
                }
                return false;
            }
        }
    }
    if key.code == KeyCode::F(2) {
        if app.chat_active {
            // Chat pane: F2 focuses it (for paging), F2 again hides it.
            if app.agent_focus {
                app.agent_focus = false;
                app.chat_visible = false;
            } else {
                app.chat_visible = true;
                app.agent_focus = true;
            }
        } else if app.agent.is_none() {
            if app.spawn_agent(tx).is_ok() {
                app.agent_focus = true;
            }
        } else {
            app.agent_focus = !app.agent_focus;
        }
        // Layout changed: refit PTY/parser sizes.
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        app.resize_all(cols, rows);
        return false;
    }

    // Prompt bar focus toggle (Ctrl+P / F3).
    if is_ctrl(key, 'p') || key.code == KeyCode::F(3) {
        app.prompt_focus = !app.prompt_focus;
        return false;
    }

    // Prompt-box editing/sending (when focused, keys go to the buffer,
    // not the shell). Enter sends; Esc returns focus to the shell pane.
    if app.prompt_focus {
        if is_ctrl(key, 'c') || is_ctrl(key, 'u') {
            app.prompt.clear();
            return false;
        }
        match key.code {
            KeyCode::Enter => app.send_prompt(),
            KeyCode::Esc => app.prompt_focus = false,
            KeyCode::Backspace => {
                app.prompt.pop();
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                app.prompt.push(c);
            }
            _ => {}
        }
        return app.reap_exited();
    }

    // Chat transcript paging; the chat pane itself is display-only
    // (talk to the agent via the Ctrl+P prompt box).
    if app.chat_active {
        match key.code {
            KeyCode::PageUp => {
                app.chat_scroll = app.chat_scroll.saturating_add(3);
                return false;
            }
            KeyCode::PageDown => {
                app.chat_scroll = app.chat_scroll.saturating_sub(3);
                return false;
            }
            _ => {}
        }
        if app.agent_focus {
            return false;
        }
    }

    if let Some(bytes) = encode_key(key) {
        if let Some(tab) = app.focused_mut() {
            let _ = tab.writer.write_all(&bytes);
            let _ = tab.writer.flush();
        }
        if app.reap_exited() {
            return true;
        }
    }
    false
}

// -------------------------------------------------------------------- drawing

fn fg_color(c: VtColor) -> CtColor {
    match c {
        VtColor::Default => rgb(THEME_FG),
        VtColor::Rgb(r, g, b) => CtColor::Rgb { r, g, b },
        VtColor::Idx(i) => CtColor::AnsiValue(i),
    }
}

fn bg_color(c: VtColor) -> CtColor {
    match c {
        VtColor::Default => rgb(THEME_BG),
        VtColor::Rgb(r, g, b) => CtColor::Rgb { r, g, b },
        VtColor::Idx(i) => CtColor::AnsiValue(i),
    }
}

type StyleKey = (VtColor, VtColor, bool, bool, bool, bool);

fn emit(out: &mut impl Write, style: &StyleKey, text: &str) -> Result<(), String> {
    let (fg, bg, bold, italic, underlined, dim) = *style;
    queue!(
        out,
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(fg_color(fg)),
        SetBackgroundColor(bg_color(bg))
    )
    .map_err(|e| e.to_string())?;
    if bold {
        queue!(out, SetAttribute(Attribute::Bold)).map_err(|e| e.to_string())?;
    }
    if italic {
        queue!(out, SetAttribute(Attribute::Italic)).map_err(|e| e.to_string())?;
    }
    if underlined {
        queue!(out, SetAttribute(Attribute::Underlined)).map_err(|e| e.to_string())?;
    }
    if dim {
        queue!(out, SetAttribute(Attribute::Dim)).map_err(|e| e.to_string())?;
    }
    queue!(out, Print(text)).map_err(|e| e.to_string())?;
    Ok(())
}

fn draw_pane(
    out: &mut impl Write,
    tab: &ShellTab,
    x0: u16,
    y0: u16,
    width: u16,
    height: u16,
    overlay_lines: Option<&[OverlayLine]>,
) -> Result<(), String> {
    let screen = tab.parser.screen();
    // Command-block segmentation over the visible lines (heuristic).
    let lines: Vec<String> = (0..height).map(|r| line_text(screen, r, width)).collect();
    let starts: Vec<bool> = lines.iter().map(|l| is_prompt_start(l)).collect();
    let first_start = starts.iter().position(|s| *s);
    let last_start = starts.iter().rposition(|s| *s);
    for row in 0..height {
        // Block accent bar in the gutter left of the content.
        let accent = match (first_start, last_start) {
            (Some(f), Some(l)) if (row as usize) >= f => {
                if (row as usize) >= l { BLOCK_RUNNING } else { BLOCK_DONE }
            }
            _ => BLOCK_IDLE,
        };
        queue!(
            out,
            cursor::MoveTo(x0.saturating_sub(BLOCK_GUTTER), y0 + row),
            ResetColor,
            SetAttribute(Attribute::Reset),
            SetForegroundColor(rgb(accent)),
            SetBackgroundColor(rgb(THEME_BG)),
            Print("┃")
        )
        .map_err(|e| e.to_string())?;
        queue!(out, cursor::MoveTo(x0, y0 + row)).map_err(|e| e.to_string())?;
        let mut style: Option<StyleKey> = None;
        let mut text = String::new();
        for col in 0..width {
            // Warp bolds the typed command on prompt lines.
            let cmd_bold = starts.get(row as usize).copied().unwrap_or(false)
                && prompt_command_col(&lines[row as usize])
                    .is_some_and(|cc| (col as usize) >= cc);
            let cell = screen.cell(row, col);
            let (contents, key) = match cell {
                Some(c) => {
                    let key = (
                        c.fgcolor(),
                        c.bgcolor(),
                        c.bold() || cmd_bold,
                        c.italic(),
                        c.underline(),
                        c.dim(),
                    );
                    let contents = if c.has_contents() { c.contents() } else { " " };
                    // vt100 leaves continuation cells of wide chars empty.
                    (if contents.is_empty() && c.has_contents() { None } else { Some(contents) }, key)
                }
                None => (Some(" "), (VtColor::Default, VtColor::Default, false, false, false, false)),
            };
            let Some(contents) = contents else { continue };
            if style != Some(key) {
                if !text.is_empty() {
                    let s = style.unwrap();
                    emit(out, &s, &text)?;
                    text.clear();
                }
                style = Some(key);
            }
            text.push_str(contents);
        }
        if !text.is_empty() {
            emit(out, &style.unwrap(), &text)?;
        }
        queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
    }

    // Welcome/info overlay: drawn only over rows the shell left blank, so
    // real terminal content is never overwritten.
    if let Some(overlay) = overlay_lines {
        let mut next = 0usize;
        for row in 0..height {
            if next >= overlay.len() {
                break;
            }
            if !lines[row as usize].trim().is_empty() {
                continue;
            }
            let item = &overlay[next];
            next += 1;
            if item.text.is_empty() {
                continue;
            }
            let shown: String = item.text.chars().take(width as usize).collect();
            queue!(
                out,
                cursor::MoveTo(x0, y0 + row),
                ResetColor,
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(rgb(THEME_BG))
            )
            .map_err(|e| e.to_string())?;
            match item.kind {
                OverlayKind::Title | OverlayKind::Bold => {
                    queue!(
                        out,
                        SetAttribute(Attribute::Bold),
                        SetForegroundColor(rgb(THEME_FG)),
                        Print(shown.as_str())
                    )
                    .map_err(|e| e.to_string())?;
                }
                OverlayKind::Dim => {
                    queue!(
                        out,
                        SetForegroundColor(rgb(THEME_DIM)),
                        Print(shown.as_str())
                    )
                    .map_err(|e| e.to_string())?;
                }
                OverlayKind::Ok => {
                    if let Some(rest) = shown.strip_prefix('✓') {
                        queue!(
                            out,
                            SetForegroundColor(rgb(BLOCK_DONE)),
                            Print("✓")
                        )
                        .map_err(|e| e.to_string())?;
                        queue!(
                            out,
                            SetForegroundColor(rgb(THEME_FG)),
                            Print(rest)
                        )
                        .map_err(|e| e.to_string())?;
                    } else {
                        queue!(
                            out,
                            SetForegroundColor(rgb(THEME_FG)),
                            Print(shown.as_str())
                        )
                        .map_err(|e| e.to_string())?;
                    }
                }
            }
            queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
        }
        // Decorative ASCII panel on blank rows, right of the info block.
        if width >= 70 {
            let art_x = x0 + ((width as u32 * 55) / 100) as u16;
            for (i, art) in HOME_ART.iter().enumerate() {
                let row = (i + 3) as u16;
                if row >= height {
                    break;
                }
                if lines[row as usize].trim().is_empty() {
                    queue!(
                        out,
                        cursor::MoveTo(art_x, y0 + row),
                        ResetColor,
                        SetAttribute(Attribute::Reset),
                        SetForegroundColor(rgb(THEME_DIM)),
                        SetBackgroundColor(rgb(THEME_BG)),
                        Print(art)
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Greedy word-wrap `text` under `prefix` (continuation lines are indented
/// by the prefix width). Hard newlines in `text` become new visual lines.
fn wrap_prefixed(prefix: &str, text: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let cont = " ".repeat(prefix.chars().count());
    let mut out: Vec<String> = Vec::new();
    let hard_lines: Vec<&str> = if text.is_empty() { vec![""] } else { text.lines().collect() };
    for (li, hard) in hard_lines.iter().enumerate() {
        let first_prefix: &str = if li == 0 { prefix } else { &cont };
        let mut cur = first_prefix.to_owned();
        let mut cur_len = cur.chars().count();
        let mut has_word = false;
        if hard.split_whitespace().next().is_none() {
            out.push(cur.trim_end().to_owned());
            continue;
        }
        for word in hard.split_whitespace() {
            let ww = word.chars().count();
            if has_word && cur_len + 1 + ww > width {
                out.push(std::mem::take(&mut cur));
                cur = cont.clone();
                cur_len = cur.chars().count();
                has_word = false;
            }
            if has_word {
                cur.push(' ');
                cur_len += 1;
            }
            // Hard-split words longer than a whole line.
            let mut rest = word;
            while cur_len + rest.chars().count() > width {
                let take = width.saturating_sub(cur_len);
                if take == 0 {
                    out.push(std::mem::take(&mut cur));
                    cur = cont.clone();
                    cur_len = cur.chars().count();
                    continue;
                }
                let split_at = rest
                    .char_indices()
                    .nth(take)
                    .map(|(i, _)| i)
                    .unwrap_or(rest.len());
                cur.push_str(&rest[..split_at]);
                out.push(std::mem::take(&mut cur));
                cur = cont.clone();
                cur_len = cur.chars().count();
                rest = &rest[split_at..];
                if rest.is_empty() {
                    break;
                }
            }
            if !rest.is_empty() {
                cur.push_str(rest);
                cur_len += rest.chars().count();
                has_word = true;
            }
            let _ = ww;
        }
        out.push(cur);
    }
    out
}

/// Draws the OpenCode chat transcript into the right pane.
fn draw_chat(
    out: &mut impl Write,
    app: &App,
    x0: u16,
    y0: u16,
    width: u16,
    height: u16,
) -> Result<(), String> {
    for row in 0..height {
        queue!(
            out,
            cursor::MoveTo(x0, y0 + row),
            ResetColor,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(rgb(THEME_BG)),
            SetForegroundColor(rgb(THEME_FG)),
            Print(" ".repeat(width as usize))
        )
        .map_err(|e| e.to_string())?;
    }
    let mut visual: Vec<(String, u8)> = Vec::new();
    for line in &app.chat_lines {
        match line {
            ChatLine::User(t) => {
                for w in wrap_prefixed("❯ ", t, width as usize) {
                    visual.push((w, 0));
                }
            }
            ChatLine::Assistant(t) => {
                for w in wrap_prefixed("", t, width as usize) {
                    visual.push((w, 1));
                }
            }
            ChatLine::System(t) => {
                for w in wrap_prefixed("· ", t, width as usize) {
                    visual.push((w, 2));
                }
            }
        }
        visual.push((String::new(), 2));
    }
    if app.backend_busy {
        visual.push(("thinking…".into(), 2));
    }
    if visual.is_empty() {
        visual.push(("Ask the agent in the prompt box (Ctrl+P).".into(), 2));
    }
    let total = visual.len();
    let h = height as usize;
    let start = total.saturating_sub(h + app.chat_scroll);
    for (i, (text, kind)) in visual.iter().skip(start).take(h).enumerate() {
        queue!(out, cursor::MoveTo(x0, y0 + i as u16)).map_err(|e| e.to_string())?;
        match kind {
            0 => {
                if let Some(rest) = text.strip_prefix("❯ ") {
                    queue!(
                        out,
                        ResetColor,
                        SetAttribute(Attribute::Reset),
                        SetAttribute(Attribute::Bold),
                        SetForegroundColor(rgb(BLOCK_RUNNING)),
                        SetBackgroundColor(rgb(THEME_BG)),
                        Print("❯ ")
                    )
                    .map_err(|e| e.to_string())?;
                    queue!(
                        out,
                        SetForegroundColor(rgb(THEME_FG)),
                        Print(rest)
                    )
                    .map_err(|e| e.to_string())?;
                } else {
                    queue!(
                        out,
                        ResetColor,
                        SetAttribute(Attribute::Reset),
                        SetAttribute(Attribute::Bold),
                        SetForegroundColor(rgb(THEME_FG)),
                        SetBackgroundColor(rgb(THEME_BG)),
                        Print(text.as_str())
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            1 => {
                queue!(
                    out,
                    ResetColor,
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(rgb(THEME_FG)),
                    SetBackgroundColor(rgb(THEME_BG)),
                    Print(text.as_str())
                )
                .map_err(|e| e.to_string())?;
            }
            _ => {
                queue!(
                    out,
                    ResetColor,
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(rgb(THEME_DIM)),
                    SetBackgroundColor(rgb(THEME_BG)),
                    Print(text.as_str())
                )
                .map_err(|e| e.to_string())?;
            }
        }
        queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn draw(app: &App, out: &mut impl Write) -> Result<(), String> {
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    let crows = content_rows(rows);
    let (left_w, right_w) = content_layout(cols, app.right_shown());

    queue!(
        out,
        cursor::Hide,
        SetBackgroundColor(rgb(THEME_BG)),
        SetForegroundColor(rgb(THEME_FG)),
        terminal::Clear(terminal::ClearType::All)
    )
    .map_err(|e| e.to_string())?;

    // Header: Warp-like pill tabs (active pill filled, inactive dim) + "+" affordance.
    queue!(
        out,
        cursor::MoveTo(0, 0),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetBackgroundColor(rgb(THEME_BG))
    )
    .map_err(|e| e.to_string())?;
    queue!(out, Print(" ")).map_err(|e| e.to_string())?;
    let mut hx: u16 = 1;
    let mut pills: Vec<(String, bool)> = app
        .tabs
        .iter()
        .enumerate()
        .map(|(i, tab)| (format!(" {}:{} ", i + 1, tab.title), i == app.active && !app.agent_focus))
        .collect();
    if app.agent.is_some() {
        pills.push((" agent ".to_owned(), app.agent_focus));
    }
    for (label, active) in &pills {
        let w = label.chars().count() as u16;
        if hx + w > cols {
            break;
        }
        queue!(out, cursor::MoveTo(hx, 0), SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
        if *active {
            queue!(
                out,
                SetAttribute(Attribute::Bold),
                SetBackgroundColor(rgb(TAB_ACTIVE_BG)),
                SetForegroundColor(rgb(THEME_FG))
            )
            .map_err(|e| e.to_string())?;
        } else {
            queue!(
                out,
                SetBackgroundColor(rgb(THEME_BG)),
                SetForegroundColor(rgb(THEME_DIM))
            )
            .map_err(|e| e.to_string())?;
        }
        queue!(out, Print(label.as_str())).map_err(|e| e.to_string())?;
        hx += w + 1;
    }
    if hx + 3 <= cols {
        queue!(
            out,
            cursor::MoveTo(hx, 0),
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(rgb(THEME_BG)),
            SetForegroundColor(rgb(THEME_DIM)),
            Print(" + ")
        )
        .map_err(|e| e.to_string())?;
        hx += 3;
    }
    if app.agent.is_none() {
        let hint = "F2 agent pane";
        let hw = hint.chars().count() as u16;
        if cols > hx + hw + 1 {
            queue!(
                out,
                cursor::MoveTo(cols - hw - 1, 0),
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(rgb(THEME_BG)),
                SetForegroundColor(rgb(THEME_DIM)),
                Print(hint)
            )
            .map_err(|e| e.to_string())?;
        }
    }
    queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;

    // Main pane (content starts after the block gutter).
    if let Some(tab) = app.tabs.get(app.active) {
        draw_pane(
            out,
            tab,
            BLOCK_GUTTER,
            header_height(),
            term_width(left_w),
            crows,
            Some(&app.home_lines),
        )?;
    }

    // Right pane: OpenCode chat transcript when active, else agent shell.
    if app.right_shown() {
        let sep_x = left_w;
        for row in 0..crows {
            queue!(
                out,
                cursor::MoveTo(sep_x, header_height() + row),
                ResetColor,
                SetAttribute(Attribute::Reset),
                SetForegroundColor(rgb(BLOCK_IDLE)),
                SetBackgroundColor(rgb(THEME_BG)),
                Print("│")
            )
            .map_err(|e| e.to_string())?;
        }
        if app.chat_active && app.chat_visible {
            draw_chat(
                out,
                app,
                left_w + 1 + BLOCK_GUTTER,
                header_height(),
                term_width(right_w),
                crows,
            )?;
        } else if let Some(agent) = &app.agent {
            draw_pane(
                out,
                agent,
                left_w + 1 + BLOCK_GUTTER,
                header_height(),
                term_width(right_w),
                crows,
                None,
            )?;
        }
    }

    // Prompt box: bordered input at the bottom (Warp Agent CLI-like).
    // Ctrl+P/F3 focuses it; Enter sends to the agent pane, `!cmd` to the shell tab.
    let box_y = rows.saturating_sub(1 + prompt_height());
    let box_x: u16 = 2;
    let box_w: u16 = cols.saturating_sub(4).max(8);
    let inner_w = box_w.saturating_sub(2) as usize;
    let text_x = box_x + 4; // border + space + "> "
    let avail = (box_w as usize).saturating_sub(6).max(1);
    let top = format!("┌{}┐", "─".repeat(inner_w));
    let bottom = format!("└{}┘", "─".repeat(inner_w));
    let border_color = if app.prompt_focus { rgb(BLOCK_RUNNING) } else { rgb(THEME_DIM) };
    queue!(
        out,
        cursor::MoveTo(box_x, box_y),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(border_color),
        SetBackgroundColor(rgb(BAR_BG)),
        Print(top.as_str())
    )
    .map_err(|e| e.to_string())?;
    // Middle row: fill, left border, ">", text/placeholder, right border.
    queue!(
        out,
        cursor::MoveTo(box_x + 1, box_y + 1),
        SetBackgroundColor(rgb(BAR_BG)),
        Print(" ".repeat(inner_w))
    )
    .map_err(|e| e.to_string())?;
    queue!(
        out,
        cursor::MoveTo(box_x, box_y + 1),
        SetForegroundColor(border_color),
        Print("│"),
        cursor::MoveTo(box_x + 2, box_y + 1),
        Print(">")
    )
    .map_err(|e| e.to_string())?;
    if app.prompt.is_empty() {
        let placeholder = "? for shortcuts · / for commands · ← for conversations";
        let (block, ph): (&str, String) = if app.prompt_focus {
            ("█", placeholder.chars().take(avail.saturating_sub(1)).collect())
        } else {
            ("", placeholder.chars().take(avail).collect())
        };
        queue!(
            out,
            cursor::MoveTo(text_x, box_y + 1),
            SetForegroundColor(rgb(THEME_FG)),
            Print(block),
            SetForegroundColor(rgb(THEME_DIM)),
            Print(ph.as_str())
        )
        .map_err(|e| e.to_string())?;
    } else {
        let chars: Vec<char> = app.prompt.chars().collect();
        let shown: String = chars.iter().rev().take(avail).rev().collect();
        queue!(
            out,
            cursor::MoveTo(text_x, box_y + 1),
            SetForegroundColor(rgb(THEME_FG)),
            Print(shown.as_str())
        )
        .map_err(|e| e.to_string())?;
    }
    queue!(
        out,
        cursor::MoveTo(box_x + box_w - 1, box_y + 1),
        SetForegroundColor(border_color),
        Print("│"),
        cursor::MoveTo(box_x, box_y + 2),
        Print(bottom.as_str()),
        ResetColor,
        SetAttribute(Attribute::Reset)
    )
    .map_err(|e| e.to_string())?;

    // Status line under the box: agent/cwd/branch left, key hints right.
    let hints = "Ctrl+P prompt · Ctrl+T new · Ctrl+W close · Alt+1-9 switch · F2 agent";
    let left = if app.prompt_focus {
        "prompt → agent pane · Enter sends · !cmd runs in shell · Esc back ".to_owned()
    } else {
        format!("{} {} ⊢ {}  ", app.agent_label, app.status_cwd, app.status_branch)
    };
    let mut footer = left;
    let cur = footer.chars().count();
    let hints_w = hints.chars().count();
    if cur + hints_w + 1 <= cols as usize {
        while footer.chars().count() < cols as usize - hints_w {
            footer.push(' ');
        }
        footer.push_str(hints);
    }
    let mut footer: String = footer.chars().take(cols as usize).collect();
    while footer.chars().count() < cols as usize {
        footer.push(' ');
    }
    queue!(
        out,
        cursor::MoveTo(0, rows.saturating_sub(1)),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetBackgroundColor(rgb(BAR_BG)),
        SetForegroundColor(rgb(THEME_DIM)),
        Print(footer),
        SetAttribute(Attribute::Reset),
        ResetColor
    )
    .map_err(|e| e.to_string())?;

    // Cursor: prompt box when focused, else the focused pane's VT cursor.
    if app.prompt_focus {
        let shown_len = app.prompt.chars().count().min(avail);
        let cx = text_x + shown_len as u16;
        queue!(out, cursor::MoveTo(cx, box_y + 1), cursor::Show).map_err(|e| e.to_string())?;
    } else if let Some(tab) = if app.chat_active && app.agent_focus { None } else { app.focused() } {
        let screen = tab.parser.screen();
        if !screen.hide_cursor() {
            let (crow, ccol) = screen.cursor_position();
            let (x_off, w) = if app.agent_focus && app.agent.is_some() {
                (left_w + 1 + BLOCK_GUTTER, term_width(right_w))
            } else {
                (BLOCK_GUTTER, term_width(left_w))
            };
            let cx = x_off + ccol.min(w.saturating_sub(1));
            let cy = header_height() + crow.min(crows.saturating_sub(1));
            queue!(out, cursor::MoveTo(cx, cy), cursor::Show).map_err(|e| e.to_string())?;
        }
    }
    out.flush().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn layout_splits_for_agent() {
        assert_eq!(content_layout(80, false), (80, 0));
        assert_eq!(content_layout(90, true), (60, 29));
        assert_eq!(content_layout(20, true), (20, 0)); // too narrow: no agent pane
        assert_eq!(content_rows(24), 19); // header + 3-row prompt box + footer
        assert_eq!(content_rows(1), 1);
    }

    #[test]
    fn term_width_reserves_block_gutter() {
        assert_eq!(term_width(80), 78);
        assert_eq!(term_width(2), 1);
        assert_eq!(term_width(0), 1);
    }

    #[test]
    fn prompt_detection_for_blocks() {
        // PowerShell: "PS C:\path>command" — command starts after "> ".
        assert_eq!(prompt_command_col("PS C:\\> dir"), Some(8));
        // Unix prompts.
        assert!(is_prompt_start("user@host:~$ ls"));
        assert_eq!(prompt_command_col("$ ls"), Some(2));
        assert!(is_prompt_start("rahul@pc:~/proj$ cargo build"));
        // Not prompts.
        assert!(!is_prompt_start("$5 discount"));
        assert!(!is_prompt_start("hello world"));
        assert!(!is_prompt_start("total 42"));
    }

    #[test]
    fn prompt_classification() {
        assert_eq!(classify_prompt("!dir"), Some(PromptDest::Shell("dir".into())));
        assert_eq!(classify_prompt("! dir /b"), Some(PromptDest::Shell("dir /b".into())));
        assert_eq!(classify_prompt("hello agent"), Some(PromptDest::Agent("hello agent".into())));
        assert_eq!(classify_prompt("   "), None);
        assert_eq!(classify_prompt("!"), None);
        assert_eq!(classify_prompt("  fix the bug  "), Some(PromptDest::Agent("fix the bug".into())));
    }

    #[test]
    fn home_overlay_lines() {
        let v = home_lines_from(
            std::path::Path::new("/home/u/proj"),
            Some(std::path::Path::new("/home/u")),
            Some("rahul"),
            true,
            41,
            ("~/.warp_cli-local/.mcp.json".into(), false),
        );
        assert!(v[0].text.contains("warp-nano"));
        assert!(v.iter().any(|l| l.text.contains("Signed in as rahul")));
        assert!(v.iter().any(|l| l.kind == OverlayKind::Ok && l.text.contains("AGENTS.md loaded")));
        assert!(v.iter().any(|l| l.text.contains("41 skills discovered")));
        assert!(v.iter().any(|l| l.text.contains("Not configured")));
        assert!(v.iter().any(|l| l.text.contains("~/proj")));
    }

    #[test]
    fn skill_counting_requires_skill_md() {
        let dir = std::env::temp_dir().join(format!("warp-nano-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, with_skill) in [("a", true), ("b", true), ("c", false)] {
            let sub = dir.join(name);
            std::fs::create_dir_all(&sub).unwrap();
            if with_skill {
                std::fs::write(sub.join("SKILL.md"), "# skill").unwrap();
            }
        }
        assert_eq!(count_skills_in(&dir), 2);
        assert_eq!(count_skills_in(&dir.join("missing")), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_event_parsing() {
        // Real shapes from `opencode run --format json` (v2.4.5).
        let e = parse_opencode_events(
            r#"{"type":"step_start","timestamp":1,"sessionID":"ses_1","part":{"id":"p1","sessionID":"ses_1","type":"step-start"}}"#,
        );
        assert_eq!(e, vec![ChatEvent::Session("ses_1".into())]);
        let e = parse_opencode_events(
            r#"{"type":"text","timestamp":2,"sessionID":"ses_1","part":{"type":"text","text":"Hi there!"}}"#,
        );
        assert!(e.contains(&ChatEvent::Session("ses_1".into())));
        assert!(e.contains(&ChatEvent::Text("Hi there!".into())));
        let e = parse_opencode_events(
            r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"bash"}}"#,
        );
        assert!(e.contains(&ChatEvent::Tool("bash".into())));
        let e = parse_opencode_events(
            r#"{"type":"error","sessionID":"ses_1","error":{"name":"Unknown","data":{"message":"boom"}}}"#,
        );
        assert!(e.iter().any(|x| matches!(x, ChatEvent::System(s) if s.contains("boom"))));
        assert!(parse_opencode_events("not json").is_empty());
        assert!(parse_opencode_events(r#"{"type":"step_finish","part":{"type":"step-finish"}}"#)
            .is_empty());
    }

    #[test]
    fn chat_text_wrapping() {
        assert_eq!(wrap_prefixed("❯ ", "hello world", 40), vec!["❯ hello world"]);
        let w = wrap_prefixed("", "one two three four", 9);
        assert_eq!(w, vec!["one two", "three", "four"]);
        let w = wrap_prefixed("❯ ", "abcdefghij", 6);
        assert!(w.iter().all(|l| l.chars().count() <= 6), "{w:?}");
        assert_eq!(wrap_prefixed("", "a\nb", 40), vec!["a", "b"]);
        assert_eq!(wrap_prefixed("❯ ", "", 40), vec!["❯"]);
    }

    #[test]
    fn key_encoding_covers_shell_control() {
        assert_eq!(encode_key(&key(KeyCode::Enter, KeyModifiers::NONE)), Some(vec![b'\r']));
        assert_eq!(encode_key(&key(KeyCode::Backspace, KeyModifiers::NONE)), Some(vec![0x7f]));
        assert_eq!(encode_key(&key(KeyCode::Char('a'), KeyModifiers::NONE)), Some(b"a".to_vec()));
        assert_eq!(encode_key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)), Some(vec![3]));
        assert_eq!(encode_key(&key(KeyCode::Char('d'), KeyModifiers::CONTROL)), Some(vec![4]));
        assert_eq!(encode_key(&key(KeyCode::Char('x'), KeyModifiers::ALT)), Some(vec![0x1b, b'x']));
        assert_eq!(encode_key(&key(KeyCode::Left, KeyModifiers::NONE)), Some(b"\x1b[D".to_vec()));
        assert_eq!(encode_key(&key(KeyCode::Up, KeyModifiers::NONE)), Some(b"\x1b[A".to_vec()));
        assert_eq!(encode_key(&key(KeyCode::Delete, KeyModifiers::NONE)), Some(b"\x1b[3~".to_vec()));
        assert_eq!(encode_key(&key(KeyCode::F(1), KeyModifiers::NONE)), Some(b"\x1bOP".to_vec()));
        assert_eq!(encode_key(&key(KeyCode::F(2), KeyModifiers::NONE)), Some(b"\x1bOQ".to_vec()));
    }

    #[test]
    fn shortcut_detection() {
        assert!(is_ctrl(&key(KeyCode::Char('t'), KeyModifiers::CONTROL), 't'));
        assert!(is_ctrl(&key(KeyCode::Char('T'), KeyModifiers::CONTROL | KeyModifiers::SHIFT), 't'));
        assert!(!is_ctrl(&key(KeyCode::Char('t'), KeyModifiers::NONE), 't'));
        assert!(!is_ctrl(&key(KeyCode::Char('t'), KeyModifiers::CONTROL | KeyModifiers::ALT), 't'));
    }
}
