//! Nano terminal environment (`warp term`): a fullscreen text UI over real
//! shell PTYs, in the spirit of Warp's terminal (and its TUI mode).
//!
//! Selected behaviors:
//! - Full-screen alternate-screen TUI with a VT grid rendered from the
//!   shell's PTY output (ANSI colors/attributes preserved per cell run),
//!   OG Warp Dark theme (see `crate::theme`), and command-block accent
//!   bars (heuristic prompt detection: the theme accent `#19AAD8` =
//!   running block, hint grey = finished block).
//! - One shell, one terminal: no tabs (ConPTY on Windows, forkpty on
//!   Unix). `F2` switches between the shell view and the agent view.
//! - Agent view (Warp Agent CLI-like): the first prompt-box message switches
//!   the content area to a full-width conversation timeline — `❯` user
//!   lines, dim `Thought for Ns` rows, `✓` tool steps (`Ran \`…\``, `Read …`,
//!   `Grepped for …`) with a live spinner and a `:: Ns · tokens` turn
//!   footer. `F2` flips back to the shell view (the shell keeps running).
//! - Rich prompt box: cursor editing (arrows/Home/End/Ctrl+W/A/E/K/U),
//!   history (↑/↓), `@` file-mention completion and `/` command completion
//!   in a picker above the box (↑/↓ + Tab/Enter), `!cmd` runs in the shell
//!   (rendered as a slate chip, with a green `Shell mode` line under the
//!   box), and `/mode|/clear|/new|/help|/model|/exit` run locally.
//! - Keystrokes go straight to the focused shell; the shell does its own
//!   line editing. Resize propagates to PTYs and VT parsers.
//!
//! Deliberate nano cuts vs Warp: text-grid rendering (no GPU), no block
//! parsing (the shell prompt is whatever the shell prints), no tabs or
//! split panes (mouse wheel scrolls the transcript and the shell's
//! scrollback), no Warp account/server features.

use std::io::{BufRead as _, Read as _, Write};
use std::num::NonZeroU16;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::{
    cursor,
    event::{
        self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
    },
    queue,
    style::{
        Attribute, Color as CtColor, Print, ResetColor, SetAttribute, SetBackgroundColor,
        SetForegroundColor,
    },
    terminal,
};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use vt100::{Color as VtColor, Parser, Screen};

use crate::theme::*;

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

// Theme colors come from `crate::theme` (OG Warp Dark tokens).
// Header / prompt-box / footer chrome sits on `SURFACE_1`; the active
// tab pill on `SURFACE_2`.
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

// ---------------------------------------------------------- rich prompt
//
// The prompt box mirrors Warp's Agent CLI input: a real text cursor with
// editing keys, ↑/↓ history, `@` file mentions and `/` commands completed
// from a picker above the box, and a `!` shell prefix. Pure helpers here
// (no terminal state) so the behavior is unit-testable.

/// Braille spinner frames cycled while the agent is thinking / running.
const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

fn spinner_frame(elapsed: Duration) -> char {
    let idx = (elapsed.as_millis() / 80) as usize % SPINNER_FRAMES.len();
    SPINNER_FRAMES[idx]
}

/// `35s` / `1m 05s` duration formatting for turn footers.
fn fmt_elapsed(total_secs: u64) -> String {
    if total_secs < 60 {
        format!("{total_secs}s")
    } else {
        format!("{}m {:02}s", total_secs / 60, total_secs % 60)
    }
}

/// Warp Agent CLI thought row: `Thought for 3 seconds`.
fn fmt_thought(total_secs: u64) -> String {
    if total_secs < 60 {
        let noun = if total_secs == 1 { "second" } else { "seconds" };
        format!("Thought for {total_secs} {noun}")
    } else {
        format!("Thought for {}", fmt_elapsed(total_secs))
    }
}

/// `12400` -> `12.4k`, `340` -> `340` — bare counts for usage lines.
fn fmt_count(n: u64) -> String {
    if n >= 1000 {
        let k = n as f64 / 1000.0;
        if k.fract() == 0.0 {
            format!("{:.0}k", k)
        } else {
            format!("{k:.1}k")
        }
    } else {
        format!("{n}")
    }
}

/// Honest usage breakdown for `:: Ns · …` footers and live busy lines:
/// `9.9k in · 10 out · 22 reasoning · 9.8k cache`. A single summed
/// “10.0k tokens” for a one-word reply looks invented because it hides
/// that ~9.9k is OpenCode's per-turn system/tool-definition input;
/// showing the categories makes the real numbers self-evident. Zero
/// categories are omitted; a bare provider `total` (no categories)
/// falls back to `{total} tokens`.
fn usage_suffix(input: u64, output: u64, reasoning: u64, cache: u64, total: u64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if input > 0 { parts.push(format!("{} in", fmt_count(input))); }
    if output > 0 { parts.push(format!("{} out", fmt_count(output))); }
    if reasoning > 0 { parts.push(format!("{} reasoning", fmt_count(reasoning))); }
    if cache > 0 { parts.push(format!("{} cache", fmt_count(cache))); }
    if parts.is_empty() && total > 0 {
        return format!("{} tokens", fmt_count(total));
    }
    parts.join(" · ")
}

fn char_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map(|(i, _)| i).unwrap_or(s.len())
}

fn pb_insert(prompt: &mut String, cursor: &mut usize, ch: char) {
    let idx = char_byte_idx(prompt, *cursor);
    prompt.insert(idx, ch);
    *cursor += 1;
}

fn pb_backspace(prompt: &mut String, cursor: &mut usize) {
    if *cursor == 0 {
        return;
    }
    let idx = char_byte_idx(prompt, *cursor - 1);
    prompt.remove(idx);
    *cursor -= 1;
}

fn pb_delete(prompt: &mut String, cursor: &mut usize) {
    if *cursor >= prompt.chars().count() {
        return;
    }
    let idx = char_byte_idx(prompt, *cursor);
    prompt.remove(idx);
}

/// Ctrl+W: delete back to the previous word boundary (skipping spaces).
fn pb_delete_word_back(prompt: &mut String, cursor: &mut usize) {
    if *cursor == 0 {
        return;
    }
    let chars: Vec<char> = prompt.chars().collect();
    let mut i = *cursor;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    let (from, to) = (char_byte_idx(prompt, i), char_byte_idx(prompt, *cursor));
    prompt.replace_range(from..to, "");
    *cursor = i;
}

/// Visible `(start, end)` char window of the prompt for a one-line box of
/// `avail` columns, keeping `cursor` visible (Warp scrolls long input).
fn prompt_window(total: usize, cursor: usize, avail: usize) -> (usize, usize) {
    let avail = avail.max(1);
    if total <= avail {
        return (0, total);
    }
    let mut start = if cursor >= avail { cursor + 1 - avail } else { 0 };
    start = start.min(total - avail);
    if cursor == total {
        start = total - avail;
    }
    (start, start + avail)
}

/// Slash commands offered by the prompt box, as `(name, description)`.
const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("mode", "Switch between agent and shell mode"),
    ("clear", "Clear the conversation"),
    ("new", "Start a new conversation"),
    ("model", "Show backend, model and session"),
    ("help", "Show shortcuts and commands"),
    ("exit", "Quit warp-nano"),
];

/// Splits a submitted line into `(command, argument)` for `/commands`.
fn parse_slash(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let rest = line.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    if cmd.is_empty() {
        return None;
    }
    let arg = parts.next().unwrap_or("").trim().to_owned();
    Some((cmd.to_owned(), arg))
}

/// Whether a prompt line runs in the shell: a leading `!`, or `/mode shell`
/// with plain text (a leading `/` always stays a local command).
fn prompt_is_shell(line: &str, shell_mode: bool) -> bool {
    let line = line.trim_start();
    if line.starts_with('!') {
        return true;
    }
    shell_mode && !line.starts_with('/')
}

/// One row of the completion picker shown above the prompt box.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletionItem {
    label: String,
    /// Text spliced into the prompt when the item is accepted with Tab.
    insert: String,
    /// Right-aligned kind column (`File`, `Dir`, …).
    kind_label: String,
    /// Full line to execute when accepted with Enter, if any.
    exec: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionKind {
    Slash,
    Mention,
}

#[derive(Debug, Clone, PartialEq)]
struct CompletionState {
    items: Vec<CompletionItem>,
    selected: usize,
    /// Char index where the completed token starts (the `/` or `@`).
    start: usize,
    kind: CompletionKind,
}

const COMPLETION_CAP: usize = 8;

/// Computes the `@`/`/` completion picker for the prompt text before
/// `cursor`, or `None` when the cursor is not completing a token.
fn compute_completion(
    prompt: &str,
    cursor: usize,
    file_index: &[String],
) -> Option<CompletionState> {
    let chars: Vec<char> = prompt.chars().collect();
    let cursor = cursor.min(chars.len());
    let before = &chars[..cursor];
    let token_start = before
        .iter()
        .rposition(|c| c.is_whitespace())
        .map(|i| i + 1)
        .unwrap_or(0);
    let token: String = chars[token_start..cursor].iter().collect();
    let first_non_space = chars.iter().position(|c| !c.is_whitespace()).unwrap_or(0);

    // `/mode <arg>` — complete the mode name as the second word.
    if token_start > first_non_space && !token.starts_with('/') {
        let head: String = chars[..token_start].iter().collect();
        if head.trim() == "/mode" {
            let modes = [
                ("agent", "Agent mode — prompt goes to the agent"),
                ("shell", "Shell mode — prompt runs in the shell tab"),
            ];
            let items: Vec<CompletionItem> = modes
                .iter()
                .filter(|(name, _)| name.starts_with(&token.to_ascii_lowercase()))
                .map(|(name, desc)| CompletionItem {
                    label: format!("{name}  {desc}"),
                    insert: (*name).to_owned(),
                    kind_label: "mode".into(),
                    exec: Some(format!("/mode {name}")),
                })
                .take(COMPLETION_CAP)
                .collect();
            if items.is_empty() {
                return None;
            }
            return Some(CompletionState {
                items,
                selected: 0,
                start: token_start,
                kind: CompletionKind::Slash,
            });
        }
    }

    // `/command` at the start of the line.
    if token_start == first_non_space {
        if let Some(prefix) = token.strip_prefix('/') {
            let prefix = prefix.to_ascii_lowercase();
            let items: Vec<CompletionItem> = SLASH_COMMANDS
                .iter()
                .filter(|(name, _)| name.starts_with(&prefix))
                .map(|(name, desc)| CompletionItem {
                    label: format!("/{name}  {desc}"),
                    insert: if *name == "mode" {
                        format!("/{name} ")
                    } else {
                        format!("/{name}")
                    },
                    kind_label: "command".into(),
                    exec: if *name == "mode" {
                        None
                    } else {
                        Some(format!("/{name}"))
                    },
                })
                .take(COMPLETION_CAP)
                .collect();
            if items.is_empty() {
                return None;
            }
            return Some(CompletionState {
                items,
                selected: 0,
                start: token_start,
                kind: CompletionKind::Slash,
            });
        }
    }

    // `@mention` — files/dirs from the cwd index, prefix matches first.
    if let Some(query) = token.strip_prefix('@') {
        let q = query.to_ascii_lowercase();
        let mut prefix_hits: Vec<&String> = Vec::new();
        let mut substr_hits: Vec<&String> = Vec::new();
        for rel in file_index {
            let lower = rel.to_ascii_lowercase();
            if lower.starts_with(&q) {
                prefix_hits.push(rel);
            } else if lower.contains(&q) {
                substr_hits.push(rel);
            }
        }
        let items: Vec<CompletionItem> = prefix_hits
            .into_iter()
            .chain(substr_hits)
            .take(COMPLETION_CAP)
            .map(|rel| {
                let is_dir = rel.ends_with('/');
                CompletionItem {
                    label: rel.clone(),
                    insert: if is_dir {
                        format!("@{rel}")
                    } else {
                        format!("@{rel} ")
                    },
                    kind_label: if is_dir { "Dir" } else { "File" }.into(),
                    exec: None,
                }
            })
            .collect();
        if items.is_empty() {
            return None;
        }
        return Some(CompletionState {
            items,
            selected: 0,
            start: token_start,
            kind: CompletionKind::Mention,
        });
    }
    None
}

/// Relative paths (dirs with a trailing `/`) under `cwd` for `@` mentions,
/// depth ≤ 3, skipping VCS/build/hidden directories.
fn build_file_index(cwd: &std::path::Path) -> Vec<String> {
    const SKIP: &[&str] = &[".git", "target", "node_modules", ".venv", "__pycache__", ".idea", ".vscode"];
    fn walk(
        dir: &std::path::Path,
        rel: &str,
        depth: usize,
        out: &mut Vec<String>,
        budget: &mut usize,
    ) {
        if depth > 3 || *budget == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            if *budget == 0 {
                return;
            }
            *budget -= 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let path = entry.path();
            if path.is_dir() {
                if SKIP.contains(&name.as_str()) {
                    continue;
                }
                out.push(format!("{child_rel}/"));
                walk(&path, &child_rel, depth + 1, out, budget);
            } else {
                out.push(child_rel);
            }
        }
    }
    let mut out = Vec::new();
    let mut budget = 4000usize;
    walk(cwd, "", 1, &mut out, &mut budget);
    out.sort();
    out.dedup();
    out
}

/// Char ranges in the prompt that get rich styling: the leading `/command`,
/// `@mention` tokens, and the `!` shell chip (from `!` to end of line).
struct PromptRanges {
    slash: Option<(usize, usize)>,
    mentions: Vec<(usize, usize)>,
    shell_from: Option<usize>,
}

fn prompt_ranges(prompt: &str) -> PromptRanges {
    let chars: Vec<char> = prompt.chars().collect();
    let first = chars.iter().position(|c| !c.is_whitespace());
    let mut ranges = PromptRanges {
        slash: None,
        mentions: Vec::new(),
        shell_from: None,
    };
    if let Some(f) = first {
        if chars[f] == '!' {
            ranges.shell_from = Some(f);
            return ranges;
        }
        if chars[f] == '/' {
            let end = chars[f..]
                .iter()
                .position(|c| c.is_whitespace())
                .map(|p| f + p)
                .unwrap_or(chars.len());
            ranges.slash = Some((f, end));
        }
    }
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        if chars[start] == '@' && i > start + 1 {
            ranges.mentions.push((start, i));
        }
    }
    ranges
}

// ---------------------------------------------------------------------- app

struct App {
    tabs: Vec<ShellTab>,
    active: usize,
    agent: Option<ShellTab>,
    agent_focus: bool,
    /// Bottom prompt-box buffer (Warp Agent CLI-like agent input) and the
    /// cursor position as a char index into it.
    prompt: String,
    prompt_cursor: usize,
    prompt_focus: bool,
    /// Sent prompt lines, recalled with ↑/↓ while the prompt box is focused.
    prompt_history: Vec<String>,
    history_idx: Option<usize>,
    history_stash: String,
    /// Open `@`/`/` completion picker state derived from the prompt buffer.
    completion: Option<CompletionState>,
    /// `/mode shell` override: plain prompt lines run in the shell tab
    /// (still overridden per-line by a leading `!` or `/command`).
    shell_mode: bool,
    /// Relative file/dir index of the cwd for `@` mention completion.
    file_index: Vec<String>,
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
    /// Backend part id of the trailing assistant segment, so streamed
    /// deltas of one part merge while distinct parts stay separate
    /// paragraphs (OpenCode emits completed parts, one event each).
    last_text_id: Option<String>,
    last_reasoning_id: Option<String>,
    chat_scroll: usize,
    /// How many lines the transcript can scroll back by, measured by the
    /// last `draw_chat` (the renderer knows the wrapped line count; the
    /// wheel handler does not). Keeps the wheel from scrolling into blank
    /// space below the first message.
    chat_max: std::cell::Cell<usize>,
    /// Rendered transcript lines, reused across frames (see `ChatRender`).
    chat_cache: std::cell::RefCell<ChatRender>,
    backend_busy: bool,
    /// Turn timing for the Warp-style `Thought for …` / `:: Ns` rows.
    turn_start: Option<Instant>,
    thought_start: Option<Instant>,
    /// Usage accumulated from `step_finish` events during the current turn.
    turn_tokens: u64,
    turn_input: u64,
    turn_output: u64,
    turn_reasoning: u64,
    turn_cache: u64,
    turn_cost: f64,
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
    v.push(line("", OverlayKind::Dim));
    v.push(line("Ask in the prompt box below — @ files · / commands · ! shell", OverlayKind::Dim));
    v.push(line("Prompt starts focused — Esc toggles shell · F2 toggles views", OverlayKind::Dim));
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

/// Where a submitted prompt-bar line goes.
#[derive(Debug, PartialEq, Eq)]
enum PromptDest {
    /// `!command` — run in the active shell tab.
    Shell(String),
    /// Plain text — send to the agent pane (starts it on first use).
    Agent(String),
}

/// One logical line of the agent chat transcript (Warp Agent CLI timeline:
/// user prompt, dim thought rows, `✓` tool steps, assistant prose, and a
/// `:: Ns · tokens` footer per turn).
#[derive(Debug, Clone, PartialEq)]
enum ChatLine {
    User(String),
    Assistant(String),
    /// Pre-formatted `Thought for 3 seconds` row.
    Thought(String),
    /// Model reasoning text, when the backend emits it as plaintext
    /// (many providers encrypt it — then only token counts exist).
    Reasoning(String),
    /// One tool call; `running` lines update in place when completion
    /// events for the same backend call id arrive.
    Tool {
        id: String,
        summary: String,
        running: bool,
        failed: bool,
        has_detail: bool,
    },
    /// Per-turn footer: `:: 35s · 12.4k tokens`.
    Meta(String),
    System(String),
}

/// One backend tool-call update (start, then completion for the same id).
#[derive(Debug, Clone, PartialEq)]
struct ToolEvent {
    id: String,
    summary: String,
    running: bool,
    failed: bool,
    has_detail: bool,
}

/// Events streamed from the OpenCode backend worker thread.
#[derive(Debug, Clone, PartialEq)]
enum ChatEvent {
    /// Assistant text part (`id` = backend part id, may be empty).
    Text { id: String, text: String },
    /// Reasoning part text (`id` = backend part id, may be empty).
    Reasoning { id: String, text: String },
    Tool(ToolEvent),
    /// Token/cost usage reported by a `step_finish` part, broken down
    /// by category exactly as the provider reported it.
    Usage { input: u64, output: u64, reasoning: u64, cache: u64, total: u64, cost: f64 },
    System(String),
    Session(String),
    Done { ok: bool, msg: String },
}

fn input_str(input: Option<&serde_json::Value>, keys: &[&str]) -> Option<String> {
    let input = input?;
    keys.iter().filter_map(|k| input.get(*k).and_then(|x| x.as_str())).next().map(str::to_owned)
}

fn clip_summary(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max { s } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn grep_match_count(output: &str) -> Option<usize> {
    // OpenCode grep output begins e.g. "Found 12 matches".
    let rest = output.trim().strip_prefix("Found ")?;
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse().ok()
}

/// Warp-style one-line summary for a backend tool call, from its input
/// args (and completion output where cheap): `Grepped for … in …, N
/// matching files`, `` Ran `cmd` ``, `Read input.rs, TECH.md`, …
fn tool_summary(tool: &str, input: Option<&serde_json::Value>, output: &str, title: Option<&str>) -> String {
    let base = |rel: &str| rel.rsplit(['/', '\\']).next().unwrap_or(rel).to_owned();
    let s = match tool {
        "bash" => match input_str(input, &["command", "cmd"]) {
            Some(cmd) => format!("Ran `{cmd}`"),
            None => "Ran a command".to_owned(),
        },
        "grep" => {
            let pat = input_str(input, &["pattern", "query"]).unwrap_or_else(|| "…".into());
            let mut s = format!("Grepped for {pat}");
            if let Some(path) = input_str(input, &["path", "include"]) {
                s.push_str(&format!(" in {path}"));
            }
            if let Some(n) = grep_match_count(output) {
                s.push_str(&format!(", {n} matching files"));
            }
            s
        }
        "read" => match input_str(input, &["filePath", "path", "file"]) {
            Some(p) => format!("Read {}", p.replace(',', ", ").split(',').map(|x| base(x.trim())).collect::<Vec<_>>().join(", ")),
            None => "Read a file".to_owned(),
        },
        "edit" | "multiedit" => match input_str(input, &["filePath", "path", "file"]) {
            Some(p) => format!("Edited {}", base(&p)),
            None => "Edited a file".to_owned(),
        },
        "write" => match input_str(input, &["filePath", "path", "file"]) {
            Some(p) => format!("Wrote {}", base(&p)),
            None => "Wrote a file".to_owned(),
        },
        "glob" => match input_str(input, &["pattern", "path"]) {
            Some(p) => format!("Globbed for {p}"),
            None => "Globbed for files".to_owned(),
        },
        "list" => match input_str(input, &["path", "dirPath"]) {
            Some(p) => format!("Listed {p}"),
            None => "Listed a directory".to_owned(),
        },
        "webfetch" => match input_str(input, &["url", "href"]) {
            Some(u) => format!("Fetched {u}"),
            None => "Fetched a URL".to_owned(),
        },
        "websearch" => match input_str(input, &["query", "q"]) {
            Some(q) => format!("Searched the web for {q}"),
            None => "Searched the web".to_owned(),
        },
        "task" => match input_str(input, &["description", "prompt", "subject"]) {
            Some(d) => format!("Ran a subagent: {}", clip_summary(&d, 60)),
            None => "Ran a subagent".to_owned(),
        },
        _ => title.map(str::to_owned).unwrap_or_else(|| tool.to_owned()),
    };
    clip_summary(&s, 110)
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
                let id = v.pointer("/part/id").and_then(|x| x.as_str()).unwrap_or("").to_owned();
                out.push(ChatEvent::Text { id, text: t.to_owned() });
            }
        }
        Some("reasoning") => {
            // Plaintext reasoning parts (some providers/backends emit
            // them; OpenCode's current ones encrypt reasoning — see
            // ChatLine::Reasoning — in which case no such event exists
            // and only the token counts are visible).
            if let Some(t) = v.pointer("/part/text").and_then(|x| x.as_str()) {
                let id = v.pointer("/part/id").and_then(|x| x.as_str()).unwrap_or("").to_owned();
                out.push(ChatEvent::Reasoning { id, text: t.to_owned() });
            }
        }
        Some(other) if other.starts_with("session.reasoning") => {
            // v2-style events, defensively: only non-empty plaintext.
            if let Some(t) = v.pointer("/data/text").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                out.push(ChatEvent::Reasoning { id: String::new(), text: t.to_owned() });
            }
        }
        Some("tool_use") | Some("tool") => {
            let part = v.get("part");
            let name = part.and_then(|p| p.get("tool")).and_then(|x| x.as_str()).unwrap_or("tool");
            let state = part.and_then(|p| p.get("state"));
            let status = state.and_then(|s| s.get("status")).and_then(|x| x.as_str()).unwrap_or("");
            let input = state.and_then(|s| s.get("input")).or_else(|| part.and_then(|p| p.get("input"))).or_else(|| part.and_then(|p| p.get("args")));
            let output = state.and_then(|s| s.get("output")).and_then(|x| x.as_str()).unwrap_or("");
            let title = state.and_then(|s| s.get("title")).and_then(|x| x.as_str()).or_else(|| part.and_then(|p| p.get("title")).and_then(|x| x.as_str()));
            let id = part.and_then(|p| p.get("callID").or_else(|| p.get("id"))).and_then(|x| x.as_str()).unwrap_or(name).to_owned();
            let done = status == "completed" || status == "error";
            out.push(ChatEvent::Tool(ToolEvent {
                summary: tool_summary(name, input, output, title),
                id,
                running: !done,
                failed: status == "error",
                has_detail: done && !output.trim().is_empty(),
            }));
        }
        Some("step_finish") => {
            let part = v.get("part");
            // Exact per-step token count, no estimates: OpenCode reports
            // input/output/reasoning/cache.{read,write} separately (no
            // total field in v2.5; verified against a live capture where
            // cache.read is disjoint from input). Sum every category the
            // provider actually processed; trust `total` if one appears.
            let tok = |ptr: &str| part.and_then(|p| p.pointer(ptr)).and_then(|x| x.as_u64()).unwrap_or(0);
            let input = tok("/tokens/input");
            let output = tok("/tokens/output");
            let reasoning = tok("/tokens/reasoning");
            let cache = tok("/tokens/cache/read") + tok("/tokens/cache/write");
            let total = part.and_then(|p| p.pointer("/tokens/total")).and_then(|x| x.as_u64())
                .filter(|t| *t > 0)
                .unwrap_or_else(|| input + output + reasoning + cache);
            let cost = part.and_then(|p| p.get("cost")).and_then(|x| x.as_f64()).unwrap_or(0.0);
            if total > 0 || cost > 0.0 {
                out.push(ChatEvent::Usage { input, output, reasoning, cache, total, cost });
            }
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

/// Picks the most spawnable candidate from `where`/`which`/PATH results:
/// a real `.exe` first, then the actual binary an npm `.cmd` shim points
/// at (`node_modules/@opencode/cli/bin/opencode.exe`), then the `.cmd`
/// shim itself. Extensionless/`.ps1` shims are skipped on Windows —
//  `CreateProcess` cannot run them, which is exactly the bare
/// `Command::new("opencode")` "program not found" failure.
fn prefer_opencode(cands: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    let ext = |p: &std::path::PathBuf| {
        p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
    };
    #[cfg(not(windows))]
    {
        return cands.first().cloned();
    }
    #[cfg(windows)]
    {
        for p in cands {
            if matches!(ext(p).as_str(), "exe" | "com") {
                return Some(p.clone());
            }
        }
        for p in cands {
            if matches!(ext(p).as_str(), "cmd" | "bat") {
                if let Some(dir) = p.parent() {
                    for rel in [
                        "node_modules/@opencode/cli/bin/opencode.exe",
                        "node_modules/opencode-ai/bin/opencode.exe",
                    ] {
                        let derived = dir.join(rel);
                        if derived.is_file() {
                            return Some(derived);
                        }
                    }
                }
            }
        }
        for p in cands {
            if matches!(ext(p).as_str(), "cmd" | "bat") {
                return Some(p.clone());
            }
        }
        None
    }
}

/// Existing `opencode` executables from `where`/`which`, a PATH+PATHEXT
/// scan, and well-known install locations (opencode installer, bun,
/// scoop, chocolatey, npm global). Only paths that exist are returned.
fn opencode_candidates() -> Vec<std::path::PathBuf> {
    let mut out: Vec<std::path::PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        if let Ok(o) = std::process::Command::new("where.exe").arg("opencode").output() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let p = std::path::PathBuf::from(line.trim());
                if p.is_file() && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(o) = std::process::Command::new("which").arg("opencode").output() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let p = std::path::PathBuf::from(line.trim());
                if p.is_file() && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        let exts: Vec<String> = if cfg!(windows) {
            std::env::var("PATHEXT")
                .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
                .split(';')
                .map(|e| e.trim().to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect()
        } else {
            vec![String::new()]
        };
        for dir in std::env::split_paths(&path_var) {
            for ext in &exts {
                let p = dir.join(format!("opencode{ext}"));
                if p.is_file() && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    if let Some(home) = home_dir() {
        let mut known = vec![
            home.join(".opencode/bin/opencode.exe"),
            home.join(".opencode/bin/opencode"),
        ];
        #[cfg(windows)]
        {
            known.push(home.join(".bun/bin/opencode.exe"));
            known.push(home.join("scoop/shims/opencode.exe"));
            known.push(home.join("scoop/shims/opencode.cmd"));
            if let Some(appdata) = std::env::var_os("APPDATA") {
                let npm = std::path::PathBuf::from(&appdata).join("npm");
                known.push(npm.join("node_modules/@opencode/cli/bin/opencode.exe"));
                known.push(npm.join("opencode.cmd"));
            }
            known.push(std::path::PathBuf::from(r"C:\ProgramData\chocolatey\bin\opencode.exe"));
        }
        for p in known {
            if p.is_file() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Resolves the OpenCode backend binary: `$WARP_NANO_OPENCODE_BIN`, else
/// the best existing candidate on PATH/`where`/well-known locations,
/// else bare `"opencode"` (letting the spawn error speak for itself).
fn resolve_opencode_bin() -> String {
    if let Ok(b) = std::env::var("WARP_NANO_OPENCODE_BIN") {
        if !b.trim().is_empty() {
            return b;
        }
    }
    prefer_opencode(&opencode_candidates())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "opencode".to_owned())
}

fn is_batch_shim(bin: &str) -> bool {
    let lower = bin.to_ascii_lowercase();
    lower.ends_with(".cmd") || lower.ends_with(".bat")
}

/// Spawns the backend, retrying `.cmd`/`.bat` shims through `cmd.exe /C`
/// when a direct spawn fails (older CreateProcess behavior).
fn spawn_backend(
    bin: &str,
    args: &[String],
    cwd: &std::path::Path,
) -> std::io::Result<std::process::Child> {
    let direct = std::process::Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    match direct {
        Ok(c) => Ok(c),
        Err(e) => {
            if cfg!(windows) && is_batch_shim(bin) {
                let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
                std::process::Command::new(comspec)
                    .arg("/C")
                    .arg(bin)
                    .args(args)
                    .current_dir(cwd)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .map_err(|_| e)
            } else {
                Err(e)
            }
        }
    }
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
        let bin = resolve_opencode_bin();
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
        let mut child = match spawn_backend(&bin, &args, &cwd) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(ChatEvent::System(format!(
                    "failed to start {bin}: {e} — install OpenCode (npm i -g opencode-ai) or set WARP_NANO_OPENCODE_BIN to the full path of opencode.exe"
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
                    let _ = tx.send(ChatEvent::Text { id: String::new(), text: t.to_owned() });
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
    /// Agent view: the full-width Warp-style conversation timeline.
    fn agent_view(&self) -> bool {
        self.chat_active && self.chat_visible
    }

    /// Whether the split right pane (external agent shell) is shown.
    fn split_shown(&self) -> bool {
        !self.agent_view() && self.agent.is_some()
    }

    fn spinner(&self) -> char {
        spinner_frame(self.turn_start.map(|t| t.elapsed()).unwrap_or_default())
    }

    /// Closes a pending thought segment into a `Thought for …` row.
    fn close_thought(&mut self) {
        if let Some(start) = self.thought_start.take() {
            let secs = start.elapsed().as_secs();
            if secs >= 1 {
                self.chat_lines.push(ChatLine::Thought(fmt_thought(secs)));
            }
        }
    }

    fn refresh_completion(&mut self) {
        self.completion = compute_completion(&self.prompt, self.prompt_cursor, &self.file_index);
    }

    /// Splices the selected completion item into the prompt at its token.
    /// Returns the item so Enter-accept can execute slash commands.
    fn accept_completion(&mut self) -> Option<CompletionItem> {
        let comp = self.completion.take()?;
        let item = comp.items.get(comp.selected)?.clone();
        let cur = self.prompt_cursor;
        let (from, to) = (char_byte_idx(&self.prompt, comp.start), char_byte_idx(&self.prompt, cur));
        self.prompt.replace_range(from..to, &item.insert);
        self.prompt_cursor = comp.start + item.insert.chars().count();
        self.refresh_completion();
        Some(item)
    }

    /// Executes a local `/command`; returns true when the app should quit.
    fn run_slash(&mut self, cmd: &str, arg: &str) -> bool {
        match cmd {
            "clear" => self.chat_lines.clear(),
            "new" => {
                self.chat_lines.clear();
                self.opencode_session = None;
                self.chat_scroll = 0;
            }
            "exit" | "quit" => return true,
            "mode" => match arg {
                "shell" => { self.shell_mode = true; self.chat_lines.push(ChatLine::System("Shell mode — prompt lines now run in the shell tab. /mode agent to switch back.".into())); }
                "agent" => { self.shell_mode = false; self.chat_lines.push(ChatLine::System("Agent mode — prompt lines go to the agent.".into())); }
                "" => { self.shell_mode = !self.shell_mode; self.chat_lines.push(ChatLine::System(format!("{} mode.", if self.shell_mode { "Shell" } else { "Agent" }))); }
                other => self.chat_lines.push(ChatLine::System(format!("unknown mode '{other}' — try /mode agent or /mode shell"))),
            },
            "model" => {
                let model = std::env::var("WARP_NANO_MODEL").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "<opencode default>".into());
                let ses = self.opencode_session.as_deref().unwrap_or("<new session on first message>");
                self.chat_lines.push(ChatLine::System(format!("backend: {} · model: {model} · session: {ses}", self.agent_label)));
            }
            "help" => {
                for line in [
                    "Shortcuts: prompt focused by default · Enter send · !cmd shell · @ files · / commands · ↑↓ history/completion · Esc toggles prompt/shell",
                    "Keys: F2 agent/shell view · wheel / PgUp/PgDn scroll · Esc prompt/shell · Ctrl+D exit (one shell, no tabs)",
                    "Commands: /mode [agent|shell] · /clear · /new · /model · /help · /exit",
                ] { self.chat_lines.push(ChatLine::System(line.into())); }
            }
            other => self.chat_lines.push(ChatLine::System(format!("unknown command /{other} — try /help"))),
        }
        false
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

    /// Starts the one shell this terminal runs (there are no tabs; the
    /// `tabs` vec exists only so the "the shell exited" check has one
    /// obvious place to live).
    fn spawn_shell(&mut self, tx: &Sender<(u64, Bytes)>, title: Option<&str>) -> Result<(), String> {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let (left_w, _) = content_layout(cols, self.split_shown());
        let cols = if self.split_shown() { left_w } else { cols };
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

    /// Submits the prompt-box buffer. Returns true when the app should quit
    /// (`/exit`). `!cmd` and `/mode shell` lines run in the active shell
    /// tab, `/commands` run locally, anything else goes to the agent.
    fn send_prompt(&mut self) -> bool {
        let line = std::mem::take(&mut self.prompt);
        self.prompt_cursor = 0;
        self.completion = None;
        self.history_idx = None;
        let trimmed = line.trim().to_owned();
        if trimmed.is_empty() {
            return false;
        }
        if !trimmed.starts_with('!') {
            if trimmed == "?" {
                self.chat_active = true;
                self.chat_visible = true;
                return self.run_slash("help", "");
            }
            if let Some((cmd, arg)) = parse_slash(&trimmed) {
                if matches!(cmd.as_str(), "clear" | "new" | "help" | "model" | "exit" | "quit" | "mode") {
                    return self.run_slash(&cmd, &arg);
                }
                self.chat_lines.push(ChatLine::System(format!("unknown command /{cmd} — try /help")));
                self.chat_active = true;
                self.chat_visible = true;
                return false;
            }
        }
        let history_line = trimmed.clone();
        let dest = if prompt_is_shell(&line, self.shell_mode) {
            let cmd = trimmed.strip_prefix('!').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
                .or_else(|| if trimmed.starts_with('!') { None } else { Some(trimmed.clone()) });
            cmd.map(PromptDest::Shell)
        } else {
            classify_prompt(&line).map(|d| match d { PromptDest::Shell(c) => PromptDest::Shell(c), PromptDest::Agent(t) => PromptDest::Agent(t) })
        };
        let Some(dest) = dest else { return false };
        if self.prompt_history.last() != Some(&history_line) {
            self.prompt_history.push(history_line);
        }
        match dest {
            PromptDest::Shell(cmd) => {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    // Show the command and its output, not history.
                    tab.parser.screen_mut().set_scrollback(0);
                    let _ = tab.writer.write_all(cmd.as_bytes());
                    let _ = tab.writer.write_all(b"\r");
                    let _ = tab.writer.flush();
                }
            }
            PromptDest::Agent(text) => self.start_backend_turn(text),
        }
        false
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
        self.prompt_focus = true;
        self.turn_start = Some(Instant::now());
        self.thought_start = Some(Instant::now());
        self.turn_tokens = 0;
        self.turn_input = 0;
        self.turn_output = 0;
        self.turn_reasoning = 0;
        self.turn_cache = 0;
        self.turn_cost = 0.0;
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

    fn resize_all(&mut self, cols: u16, rows: u16) {
        let crows = content_rows(rows);
        let (left_w, right_w) = content_layout(cols, self.split_shown());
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
        prompt_cursor: 0,
        // The prompt box starts focused: just type to talk to the agent.
        // Esc toggles to the shell tab (and back). There is no Ctrl+P.
        prompt_focus: true,
        last_text_id: None,
        last_reasoning_id: None,
        prompt_history: Vec::new(),
        history_idx: None,
        history_stash: String::new(),
        completion: None,
        shell_mode: false,
        file_index: build_file_index(&std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))),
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
        chat_max: std::cell::Cell::new(0),
        chat_cache: std::cell::RefCell::new(ChatRender::default()),
        backend_busy: false,
        turn_start: None,
        thought_start: None,
        turn_tokens: 0,
        turn_input: 0,
        turn_output: 0,
        turn_reasoning: 0,
        turn_cache: 0,
        turn_cost: 0.0,
        opencode_session: None,
        chat_tx,
        chat_rx,
        rx,
        next_id: 1,
    };
    if let Err(e) = app.spawn_shell(&tx, None) {
        eprintln!("error: {e}");
        return 1;
    }

    if terminal::enable_raw_mode().is_err() {
        eprintln!("error: failed to enable raw terminal mode (a TTY is required for `warp term`)");
        return 1;
    }
    let mut stdout = std::io::stdout();
    // Mouse capture, wheel only: `?1000` (button/wheel presses, not every
    // pointer move — motion tracking floods the event queue and makes the
    // whole UI feel laggy) plus `?1006` for SGR coordinates.
    let _ = queue!(stdout, terminal::EnterAlternateScreen, cursor::Hide);
    let _ = stdout.write_all(b"\x1b[?1000h\x1b[?1006h");
    let _ = stdout.flush();

    let result = run_loop(&mut app, &tx);

    let _ = stdout.write_all(b"\x1b[?1006l\x1b[?1000l");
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

/// One independently re-playable slice of a drawn frame.
struct FrameChunk {
    /// Screen row the chunk starts on (`None` for the bytes before the
    /// first cursor move: cursor hide, default colors, …).
    row: Option<u16>,
    bytes: Vec<u8>,
}

/// Splits a drawn frame into chunks that each start with an absolute
/// cursor move. A chunk therefore repaints exactly the cells it names and
/// disturbs nothing else, which makes chunks independently re-playable.
fn split_chunks(buf: &[u8]) -> Vec<FrameChunk> {
    let mut starts: Vec<(usize, Option<u16>)> = Vec::new();
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b'[' {
            let mut j = i + 2;
            while j < buf.len() && !(0x40..=0x7e).contains(&buf[j]) {
                j += 1;
            }
            if j < buf.len() && (buf[j] == b'H' || buf[j] == b'f') {
                // CSI <row>;<col> H — 1-based row.
                let params = &buf[i + 2..j];
                let row = std::str::from_utf8(params)
                    .ok()
                    .and_then(|p| p.split(';').next())
                    .and_then(|r| r.parse::<u16>().ok())
                    .map(|r| r.saturating_sub(1));
                starts.push((i, row));
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    let mut chunks: Vec<FrameChunk> = Vec::with_capacity(starts.len() + 1);
    let first = starts.first().map_or(buf.len(), |s| s.0);
    if first > 0 {
        chunks.push(FrameChunk { row: None, bytes: buf[..first].to_vec() });
    }
    for (k, &(s, row)) in starts.iter().enumerate() {
        let e = starts.get(k + 1).map_or(buf.len(), |s| s.0);
        chunks.push(FrameChunk { row, bytes: buf[s..e].to_vec() });
    }
    chunks
}

/// Previous frame, kept as chunks, so a present only writes what changed.
///
/// Repainting the whole screen on every frame is what made scrolling
/// flicker: every wheel tick re-blanked header, transcript, prompt and
/// footer and then painted them again, and the terminal showed the
/// intermediate states. With chunk diffing a scroll rewrites only the
/// transcript rows, an idle frame writes nothing at all, and each update
/// goes out inside a synchronized-output block (`ESC[?2026h`/`l`) so the
/// terminal applies it atomically instead of painting it in pieces.
struct FrameCache {
    chunks: Vec<FrameChunk>,
    out: Vec<u8>,
    cols: u16,
    rows: u16,
    /// Whether this frame produced anything worth writing.
    dirty: bool,
}

impl FrameCache {
    fn new() -> Self {
        FrameCache { chunks: Vec::new(), out: Vec::new(), cols: 0, rows: 0, dirty: true }
    }

    /// Computes the bytes to write for `frame` at `cols`×`rows`, or
    /// `None` when the frame is identical to the previous one.
    fn diff(&mut self, frame: &[u8], cols: u16, rows: u16) -> Option<&[u8]> {
        let chunks = split_chunks(frame);
        let resized = self.cols != cols || self.rows != rows;
        self.cols = cols;
        self.rows = rows;
        self.out.clear();
        self.dirty = true;
        self.out.extend_from_slice(b"\x1b[?2026h");
        if resized {
            self.chunks.clear();
            // First frame / new size: the whole grid is ours to paint.
            self.out.extend_from_slice(b"\x1b[2J");
        }
        if self.chunks.len() != chunks.len() {
            // The drawing sequence changed shape (picker opened, view
            // switched, …): chunk n no longer maps to the same place, so
            // clear and repaint everything rather than compare mismatched
            // chunks. This happens on layout changes only, never on a
            // steady-state frame, so it does not flicker.
            self.out.extend_from_slice(b"\x1b[2J");
            self.out.extend_from_slice(frame);
        } else {
            // Compare row by row. A single row is often painted by several
            // chunks (blank it, then draw on it), and the later chunk may
            // rely on colors the earlier one set, so a changed row emits
            // all of its chunks in order — never a lone fragment painted
            // onto a background the terminal no longer has.
            let mut changed = false;
            let mut i = 0;
            while i < chunks.len() {
                let mut j = i + 1;
                while j < chunks.len() && chunks[i].row.is_some() && chunks[j].row == chunks[i].row {
                    j += 1;
                }
                if (i..j).any(|k| chunks[k].bytes != self.chunks[k].bytes) {
                    for chunk in &chunks[i..j] {
                        self.out.extend_from_slice(&chunk.bytes);
                    }
                    changed = true;
                }
                i = j;
            }
            self.dirty = changed;
        }
        self.out.extend_from_slice(b"\x1b[?2026l");
        self.chunks = chunks;
        if self.dirty { Some(&self.out) } else { None }
    }
}

/// Renders one frame into a scratch buffer, diffs it against the previous
/// frame and writes only the changed chunks, in one write.
fn present(
    app: &App,
    stdout: &mut impl Write,
    frame: &mut Vec<u8>,
    cache: &mut FrameCache,
    last_draw: &mut Instant,
) -> Result<(), String> {
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    frame.clear();
    draw(app, frame)?;
    if let Some(bytes) = cache.diff(frame, cols, rows) {
        stdout.write_all(bytes).map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
    }
    *last_draw = Instant::now();
    Ok(())
}

fn run_loop(app: &mut App, tx: &Sender<(u64, Bytes)>) -> Result<(), String> {
    let mut stdout = std::io::stdout();
    let mut frame: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut cache = FrameCache::new();
    let mut last_draw = Instant::now();
    // Pending scroll position change awaiting a throttled present.
    let mut mouse_dirty = false;
    present(app, &mut stdout, &mut frame, &mut cache, &mut last_draw)?;

    loop {
        // Drain PTY output.
        let mut dirty = false;
        while let Ok((id, bytes)) = app.rx.try_recv() {
            if let Some(tab) = app.tab_by_id_mut(id) {
                tab.parser.process(&bytes);
                dirty = true;
            }
        }

        // Drain OpenCode backend chat events into the Warp-style timeline.
        while let Ok(ev) = app.chat_rx.try_recv() {
            match ev {
                ChatEvent::Text { id, text } => {
                    app.last_reasoning_id = None;
                    // Events arrive live as the backend emits them. Merge
                    // deltas of the same part; a new part id starts a new
                    // paragraph instead of gluing onto the previous one.
                    let same_part = !id.is_empty()
                        && app.last_text_id.as_deref() == Some(id.as_str())
                        && matches!(app.chat_lines.last(), Some(ChatLine::Assistant(_)));
                    if !same_part {
                        app.close_thought();
                        app.chat_lines.push(ChatLine::Assistant(text));
                    } else if let Some(ChatLine::Assistant(last)) = app.chat_lines.last_mut() {
                        last.push_str(&text);
                    }
                    app.last_text_id = Some(id);
                    // Scroll position preserved: a user reading history
                    // (wheel/PgUp) is not yanked to the bottom by new text.
                }
                ChatEvent::Reasoning { id, text } => {
                    let same_part = !id.is_empty()
                        && app.last_reasoning_id.as_deref() == Some(id.as_str())
                        && matches!(app.chat_lines.last(), Some(ChatLine::Reasoning(_)));
                    if !same_part {
                        app.close_thought();
                        app.chat_lines.push(ChatLine::Reasoning(text));
                    } else if let Some(ChatLine::Reasoning(last)) = app.chat_lines.last_mut() {
                        last.push_str(&text);
                    }
                    app.last_reasoning_id = Some(id);
                }
                ChatEvent::Tool(tool) => {
                    app.last_text_id = None;
                    app.last_reasoning_id = None;
                    if tool.running {
                        app.close_thought();
                    }
                    let existing = app.chat_lines.iter_mut().rev().find(|l| matches!(l, ChatLine::Tool { id, .. } if *id == tool.id));
                    match existing {
                        Some(ChatLine::Tool { summary, running, failed, has_detail, .. }) => {
                            *summary = tool.summary;
                            *running = tool.running;
                            *failed = tool.failed;
                            *has_detail = tool.has_detail;
                        }
                        _ => app.chat_lines.push(ChatLine::Tool {
                            id: tool.id,
                            summary: tool.summary,
                            running: tool.running,
                            failed: tool.failed,
                            has_detail: tool.has_detail,
                        }),
                    }
                    if tool.running {
                        // spinner row replaces any pending thought visually
                    } else {
                        app.thought_start = Some(Instant::now());
                    }
                }
                ChatEvent::Usage { input, output, reasoning, cache, total, cost } => {
                    app.turn_tokens += total;
                    app.turn_input += input;
                    app.turn_output += output;
                    app.turn_reasoning += reasoning;
                    app.turn_cache += cache;
                    app.turn_cost += cost;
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
                    app.last_text_id = None;
                    app.last_reasoning_id = None;
                    app.close_thought();
                    if let Some(start) = app.turn_start.take() {
                        let secs = start.elapsed().as_secs();
                        if secs >= 1 || app.turn_tokens > 0 {
                            let mut meta = format!(":: {}", fmt_elapsed(secs));
                            let usage = usage_suffix(app.turn_input, app.turn_output, app.turn_reasoning, app.turn_cache, app.turn_tokens);
                            if !usage.is_empty() {
                                meta.push_str(&format!(" · {usage}"));
                            } else if app.turn_cost > 0.0 {
                                meta.push_str(&format!(" · ${:.2}", app.turn_cost));
                            }
                            app.chat_lines.push(ChatLine::Meta(meta));
                        }
                    }
                    app.turn_tokens = 0;
                    app.turn_cost = 0.0;
                    if !ok && !msg.trim().is_empty() {
                        app.chat_lines.push(ChatLine::System(msg.trim().to_owned()));
                    }
                    // (scroll position preserved — see Text handler)
                }
            }
            dirty = true;
        }

        // Live spinner/thought clock while a turn is running — throttled
        // to ~10fps (the spinner itself cycles at 80ms); redrawing every
        // 30ms poll tick made the whole screen blink while busy.
        if app.backend_busy && last_draw.elapsed() >= Duration::from_millis(100) {
            dirty = true;
        }

        if app.reap_exited() {
            break;
        }

        // Drain every pending input event before presenting. A wheel
        // gesture arrives as a burst of Scroll events (plus constant
        // Moved noise under mouse capture); presenting after each one
        // repainted the full screen dozens of times per gesture —
        // visible as flicker while scrolling. Coalesce bursts, and
        // throttle mouse-driven presents to ~30fps.
        let poll_ms = if mouse_dirty { 10 } else { 30 };
        if event::poll(Duration::from_millis(poll_ms)).map_err(|e| e.to_string())? {
            let mut quit = false;
            loop {
                match event::read().map_err(|e| e.to_string())? {
                    Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                        if handle_key(app, tx, &key) {
                            quit = true;
                            break;
                        }
                        dirty = true;
                    }
                    Event::Resize(cols, rows) => {
                        app.resize_all(cols, rows);
                        dirty = true;
                    }
                    Event::Mouse(m) => {
                        if handle_mouse(app, &m) {
                            mouse_dirty = true;
                        }
                    }
                    _ => {}
                }
                if !event::poll(Duration::ZERO).map_err(|e| e.to_string())? {
                    break;
                }
            }
            if quit {
                break;
            }
        }

        if dirty || (mouse_dirty && last_draw.elapsed() >= Duration::from_millis(33)) {
            present(app, &mut stdout, &mut frame, &mut cache, &mut last_draw)?;
            mouse_dirty = false;
        }
    }
    Ok(())
}

/// Mouse wheel: scrolls the chat transcript in the agent view (the
/// host terminal's own scrollback doesn't exist in the alternate
/// screen, which is why wheel-scrolling used to do nothing to the
/// chat). In the shell view the wheel is forwarded to the focused tab
/// as SGR mouse sequences, for shell apps that understand them.
/// Returns true only when the chat scroll position actually changed.
/// Mouse-move/drag events (constant under mouse capture) and wheels at
/// the scroll limits return false so the caller does not repaint —
/// repainting on every mouse event was the scroll flicker.
fn handle_mouse(app: &mut App, m: &MouseEvent) -> bool {
    let up = match m.kind {
        MouseEventKind::ScrollUp => true,
        MouseEventKind::ScrollDown => false,
        _ => return false,
    };
    const STEP: usize = 3;
    if app.agent_view() {
        let before = app.chat_scroll;
        let max = app.chat_max.get();
        if up {
            app.chat_scroll = (app.chat_scroll + STEP).min(max);
        } else {
            app.chat_scroll = app.chat_scroll.saturating_sub(STEP);
        }
        app.chat_scroll != before
    } else {
        // Shell view: scroll the pane's own scrollback (vt100 keeps the
        // history above the visible grid). The host terminal cannot do it
        // for us — mouse capture routes the wheel here — and forwarding
        // raw mouse sequences to the shell only wrote garbage into its
        // stdin.
        let Some(tab) = app.focused_mut() else { return false };
        let before = tab.parser.screen().scrollback();
        let max = tab.parser.screen().scrollback_len();
        let after = if up {
            (before + STEP).min(max)
        } else {
            before.saturating_sub(STEP)
        };
        tab.parser.screen_mut().set_scrollback(after);
        after != before
    }
}

/// Returns true when the app should quit.
fn handle_key(app: &mut App, _tx: &Sender<(u64, Bytes)>, key: &KeyEvent) -> bool {
    // App shortcuts first. There are no tabs: one shell, one agent view.
    // Ctrl+D exits warp term from anywhere (prompt, shell, agent view);
    // this intentionally overrides the shell EOF (^D) convention — type
    // `exit` in the shell to close just the shell.
    if is_ctrl(key, 'd') {
        return true;
    }
    if key.code == KeyCode::F(2) {
        if app.agent_view() {
            // Agent view -> back to the shell view (shell keeps running).
            app.chat_visible = false;
            app.agent_focus = false;
        } else {
            // Shell view -> agent view, prompt focused so the user can
            // just type (there is only ever this one conversation, no
            // second shell pane and no tabs).
            app.chat_active = true;
            app.chat_visible = true;
            app.agent_focus = false;
            app.prompt_focus = true;
        }
        // Layout changed: refit PTY/parser sizes.
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        app.resize_all(cols, rows);
        return false;
    }

    // No Ctrl+P/F3 focus toggle: the prompt box starts focused and Esc
    // toggles between prompt and shell (handled below / in the prompt
    // branch). Ctrl+P falls through to the shell as a plain ^P byte.

    // Transcript paging works in every focus mode (agent view included).
    if app.chat_active {
        match key.code {
            KeyCode::PageUp => {
                app.chat_scroll = (app.chat_scroll + 10).min(app.chat_max.get());
                return false;
            }
            KeyCode::PageDown => {
                app.chat_scroll = app.chat_scroll.saturating_sub(10);
                return false;
            }
            _ => {}
        }
    }

    // Prompt-box editing/sending (when focused, keys go to the buffer,
    // not the shell). Enter sends; Esc dismisses completion, then returns
    // focus to the shell pane.
    if app.prompt_focus {
        if app.completion.is_some() {
            match key.code {
                KeyCode::Down => {
                    if let Some(c) = &mut app.completion { c.selected = (c.selected + 1).min(c.items.len().saturating_sub(1)); }
                    return false;
                }
                KeyCode::Up => {
                    if let Some(c) = &mut app.completion { c.selected = c.selected.saturating_sub(1); }
                    return false;
                }
                KeyCode::Tab => { let _ = app.accept_completion(); return false; }
                KeyCode::Enter => {
                    let exec = app.completion.as_ref().and_then(|c| c.items.get(c.selected)).and_then(|i| i.exec.clone());
                    if let Some(line) = exec {
                        app.completion = None;
                        app.prompt = line;
                        app.prompt_cursor = app.prompt.chars().count();
                        return app.send_prompt();
                    }
                    let _ = app.accept_completion();
                    return false;
                }
                KeyCode::Esc => { app.completion = None; return false; }
                _ => {}
            }
        }
        if is_ctrl(key, 'c') || is_ctrl(key, 'u') {
            app.prompt.clear();
            app.prompt_cursor = 0;
            app.history_idx = None;
            app.refresh_completion();
            return false;
        }
        if is_ctrl(key, 'a') { app.prompt_cursor = 0; return false; }
        if is_ctrl(key, 'e') { app.prompt_cursor = app.prompt.chars().count(); return false; }
        if is_ctrl(key, 'k') {
            let to = char_byte_idx(&app.prompt, app.prompt_cursor);
            app.prompt.truncate(to);
            app.refresh_completion();
            return false;
        }
        if is_ctrl(key, 'w') {
            pb_delete_word_back(&mut app.prompt, &mut app.prompt_cursor);
            app.history_idx = None;
            app.refresh_completion();
            return false;
        }
        match key.code {
            KeyCode::Enter => return app.send_prompt(),
            KeyCode::Esc => {
                // Leave the prompt for the shell; from the agent view
                // this also returns to the shell view.
                app.prompt_focus = false;
                if app.agent_view() {
                    app.chat_visible = false;
                }
            }
            KeyCode::Backspace => { pb_backspace(&mut app.prompt, &mut app.prompt_cursor); app.history_idx = None; }
            KeyCode::Delete => pb_delete(&mut app.prompt, &mut app.prompt_cursor),
            KeyCode::Left => app.prompt_cursor = app.prompt_cursor.saturating_sub(1),
            KeyCode::Right => app.prompt_cursor = (app.prompt_cursor + 1).min(app.prompt.chars().count()),
            KeyCode::Home => app.prompt_cursor = 0,
            KeyCode::End => app.prompt_cursor = app.prompt.chars().count(),
            KeyCode::Up => {
                if !app.prompt_history.is_empty() {
                    match app.history_idx {
                        None => { app.history_stash = app.prompt.clone(); let i = app.prompt_history.len() - 1; app.history_idx = Some(i); app.prompt = app.prompt_history[i].clone(); }
                        Some(i) if i > 0 => { app.history_idx = Some(i - 1); app.prompt = app.prompt_history[i - 1].clone(); }
                        _ => {}
                    }
                    app.prompt_cursor = app.prompt.chars().count();
                }
            }
            KeyCode::Down => {
                if let Some(i) = app.history_idx {
                    if i + 1 < app.prompt_history.len() {
                        app.history_idx = Some(i + 1);
                        app.prompt = app.prompt_history[i + 1].clone();
                    } else {
                        app.history_idx = None;
                        app.prompt = std::mem::take(&mut app.history_stash);
                    }
                    app.prompt_cursor = app.prompt.chars().count();
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                pb_insert(&mut app.prompt, &mut app.prompt_cursor, c);
            }
            _ => {}
        }
        app.refresh_completion();
        return app.reap_exited();
    }


    // Esc in the shell re-focuses the prompt box (the way back in,
    // since there is no Ctrl+P toggle). The agent shell pane keeps its
    // own Esc semantics for interactive CLI agents like opencode.
    if key.code == KeyCode::Esc && !app.agent_focus {
        app.prompt_focus = true;
        return false;
    }

    if let Some(bytes) = encode_key(key) {
        if let Some(tab) = app.focused_mut() {
            // Typing in the shell snaps its viewport back to the live
            // bottom, like any terminal: you cannot type into history.
            tab.parser.screen_mut().set_scrollback(0);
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

/// Maps a VT cell color to a host color. Indexed colors 0..=15 go through
/// the OG Warp Dark palette (Warp re-renders ANSI with its theme palette,
/// it does not defer to the host terminal's); truecolor passes through,
/// and 256-color indexes fall back to the host palette.
fn vt_color(c: VtColor, default: Rgb) -> CtColor {
    match c {
        VtColor::Default => rgb(default),
        VtColor::Rgb(r, g, b) => CtColor::Rgb { r, g, b },
        VtColor::Idx(i) => ansi_color(i).map_or_else(|| CtColor::AnsiValue(i), rgb),
    }
}

fn fg_color(c: VtColor) -> CtColor {
    vt_color(c, FG)
}

fn bg_color(c: VtColor) -> CtColor {
    vt_color(c, BG)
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
                if (row as usize) >= l { BLOCK_RUNNING } else { BLOCK_SETTLED }
            }
            _ => BLOCK_IDLE,
        };
        queue!(
            out,
            cursor::MoveTo(x0.saturating_sub(BLOCK_GUTTER), y0 + row),
            ResetColor,
            SetAttribute(Attribute::Reset),
            SetForegroundColor(rgb(accent)),
            SetBackgroundColor(rgb(BG)),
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
                SetBackgroundColor(rgb(BG))
            )
            .map_err(|e| e.to_string())?;
            match item.kind {
                OverlayKind::Title | OverlayKind::Bold => {
                    queue!(
                        out,
                        SetAttribute(Attribute::Bold),
                        SetForegroundColor(rgb(FG)),
                        Print(shown.as_str())
                    )
                    .map_err(|e| e.to_string())?;
                }
                OverlayKind::Dim => {
                    queue!(
                        out,
                        SetForegroundColor(rgb(TEXT_SUB)),
                        Print(shown.as_str())
                    )
                    .map_err(|e| e.to_string())?;
                }
                OverlayKind::Ok => {
                    if let Some(rest) = shown.strip_prefix('✓') {
                        queue!(
                            out,
                            SetForegroundColor(rgb(SUCCESS)),
                            Print("✓")
                        )
                        .map_err(|e| e.to_string())?;
                        queue!(
                            out,
                            SetForegroundColor(rgb(FG)),
                            Print(rest)
                        )
                        .map_err(|e| e.to_string())?;
                    } else {
                        queue!(
                            out,
                            SetForegroundColor(rgb(FG)),
                            Print(shown.as_str())
                        )
                        .map_err(|e| e.to_string())?;
                    }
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

/// One styled run of assistant/reasoning text (Markdown-aware rendering).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SpanStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    code: bool,
    dim: bool,
    heading: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Span {
    text: String,
    style: SpanStyle,
}

impl Span {
    fn plain(s: &str) -> Self {
        Span { text: s.to_owned(), style: SpanStyle::default() }
    }
}

/// One visual (wrapped) transcript line: styled spans plus the legacy
/// kind tag (0 user, 1 assistant, 2 system, 3 thought, 4 tool, 5 meta,
/// 6 reasoning).
struct VLine {
    spans: Vec<Span>,
    kind: u8,
}

fn vtext(v: &VLine) -> String {
    v.spans.iter().map(|s| s.text.as_str()).collect()
}

fn push_span(out: &mut Vec<Span>, sp: Span) {
    if sp.text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.style == sp.style {
            last.text.push_str(&sp.text);
            return;
        }
    }
    out.push(sp);
}

fn find_marker(chars: &[char], from: usize, marker: &[char]) -> Option<usize> {
    if marker.is_empty() || from > chars.len() {
        return None;
    }
    chars[from..]
        .windows(marker.len())
        .position(|w| w == marker)
        .map(|p| p + from)
}

/// Parses inline Markdown (`**bold**`, `*italic*`, `` `code` ``,
/// `[text](url)`) into styled spans, inheriting `base` style.
/// Unclosed markers stay literal.
fn md_parse(s: &str, base: SpanStyle) -> Vec<Span> {
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<Span> = Vec::new();
    let mut buf = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            if let Some(end) = find_marker(&chars, i + 1, &['`']) {
                if !buf.is_empty() {
                    push_span(&mut out, Span { text: std::mem::take(&mut buf), style: base });
                }
                push_span(
                    &mut out,
                    Span {
                        text: chars[i + 1..end].iter().collect(),
                        style: SpanStyle { code: true, ..base },
                    },
                );
                i = end + 1;
                continue;
            }
        }
        if (c == '*' || c == '_') && i + 1 < chars.len() && chars[i + 1] == c {
            if let Some(end) = find_marker(&chars, i + 2, &[c, c]) {
                if !buf.is_empty() {
                    push_span(&mut out, Span { text: std::mem::take(&mut buf), style: base });
                }
                let inner: String = chars[i + 2..end].iter().collect();
                out.extend(md_parse(&inner, SpanStyle { bold: true, ..base }));
                i = end + 2;
                continue;
            }
        }
        if c == '*' || c == '_' {
            if let Some(end) = find_marker(&chars, i + 1, &[c]) {
                if !buf.is_empty() {
                    push_span(&mut out, Span { text: std::mem::take(&mut buf), style: base });
                }
                let inner: String = chars[i + 1..end].iter().collect();
                out.extend(md_parse(&inner, SpanStyle { italic: true, ..base }));
                i = end + 1;
                continue;
            }
        }
        if c == '[' {
            let close = find_marker(&chars, i + 1, &[']']);
            if let Some(close) = close.filter(|&cl| cl + 1 < chars.len() && chars[cl + 1] == '(') {
                if let Some(uend) = find_marker(&chars, close + 2, &[')']) {
                    if !buf.is_empty() {
                        push_span(&mut out, Span { text: std::mem::take(&mut buf), style: base });
                    }
                    let inner: String = chars[i + 1..close].iter().collect();
                    out.extend(md_parse(&inner, SpanStyle { underline: true, ..base }));
                    i = uend + 1;
                    continue;
                }
            }
        }
        buf.push(c);
        i += 1;
    }
    if !buf.is_empty() {
        push_span(&mut out, Span { text: buf, style: base });
    }
    out
}

fn md_inline(s: &str) -> Vec<Span> {
    md_parse(s, SpanStyle::default())
}

fn group_chars(chars: &[(char, SpanStyle)]) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for (ch, st) in chars {
        push_span(&mut out, Span { text: ch.to_string(), style: *st });
    }
    out
}

/// Word-wraps styled spans to `width`, preserving per-char styles and
/// splitting overlong words. Multiple spaces collapse to one separator.
fn wrap_spans(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    let width = width.max(8);
    let mut flat: Vec<(char, SpanStyle)> = Vec::new();
    for sp in spans {
        for ch in sp.text.chars() {
            flat.push((if ch == '\t' { ' ' } else { ch }, sp.style));
        }
    }
    let mut words: Vec<Vec<(char, SpanStyle)>> = Vec::new();
    let mut cur: Vec<(char, SpanStyle)> = Vec::new();
    for (ch, st) in flat {
        if ch == ' ' {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push((ch, st));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    if words.is_empty() {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<Span>> = Vec::new();
    let mut cur_line: Vec<(char, SpanStyle)> = Vec::new();
    let mut cur_len = 0usize;
    for word in words {
        if word.len() > width {
            if cur_len > 0 {
                lines.push(group_chars(&cur_line));
                cur_line.clear();
            }
            let mut start = 0usize;
            while word.len() - start > width {
                lines.push(group_chars(&word[start..start + width]));
                start += width;
            }
            cur_line = word[start..].to_vec();
            cur_len = cur_line.len();
            continue;
        }
        if cur_len > 0 && cur_len + 1 + word.len() > width {
            lines.push(group_chars(&cur_line));
            cur_line.clear();
            cur_len = 0;
        }
        if cur_len > 0 {
            cur_line.push((' ', word[0].1));
            cur_len += 1;
        }
        cur_line.extend(word.iter().copied());
        cur_len += word.len();
    }
    if !cur_line.is_empty() || lines.is_empty() {
        lines.push(group_chars(&cur_line));
    }
    lines
}

fn table_visuals(rows: &[Vec<String>], seps: &[bool], width: usize) -> Vec<VLine> {
    let dim = SpanStyle { dim: true, ..SpanStyle::default() };
    let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; ncols];
    for (r, sep) in rows.iter().zip(seps.iter()) {
        if !*sep {
            for (ci, cell) in r.iter().enumerate() {
                widths[ci] = widths[ci].max(cell.chars().count());
            }
        }
    }
    let total: usize = widths.iter().sum::<usize>() + if ncols > 1 { (ncols - 1) * 2 } else { 0 };
    let mut out: Vec<VLine> = Vec::new();
    for (r, sep) in rows.iter().zip(seps.iter()) {
        if *sep {
            out.push(VLine {
                spans: vec![Span { text: "─".repeat(total.min(width)), style: dim }],
                kind: 1,
            });
            continue;
        }
        let mut spans: Vec<Span> = Vec::new();
        for ci in 0..ncols {
            if ci > 0 {
                spans.push(Span::plain("  "));
            }
            let cell = r.get(ci).cloned().unwrap_or_default();
            let mut cs = md_inline(&cell);
            let clen: usize = cs.iter().map(|s| s.text.chars().count()).sum();
            if clen < widths[ci] {
                let pad = " ".repeat(widths[ci] - clen);
                if let Some(last) = cs.last_mut() {
                    last.text.push_str(&pad);
                } else {
                    cs.push(Span::plain(&pad));
                }
            }
            spans.extend(cs);
        }
        if total <= width {
            out.push(VLine { spans, kind: 1 });
        } else {
            for sp in wrap_spans(&spans, width) {
                out.push(VLine { spans: sp, kind: 1 });
            }
        }
    }
    out
}

/// Renders one assistant message's Markdown into visual lines:
/// headings (bold, markers stripped), lists (• / numbers), quotes,
/// fenced code, tables (aligned columns, ─ separator), and inline
/// bold/italic/code/links. Kind 1 throughout.
fn assistant_visuals(text: &str, width: usize) -> Vec<VLine> {
    let dim = SpanStyle { dim: true, ..SpanStyle::default() };
    let lines: Vec<&str> = if text.is_empty() { vec![""] } else { text.lines().collect() };
    let mut out: Vec<VLine> = Vec::new();
    let mut in_fence = false;
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            i += 1;
            continue;
        }
        if in_fence {
            let sp = Span {
                text: format!("  {line}"),
                style: SpanStyle { code: true, dim: true, ..SpanStyle::default() },
            };
            for wrapped in wrap_spans(&[sp], width) {
                out.push(VLine { spans: wrapped, kind: 1 });
            }
            i += 1;
            continue;
        }
        if trimmed.starts_with('|') {
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut seps: Vec<bool> = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                let cells: Vec<String> = lines[i]
                    .trim()
                    .trim_matches('|')
                    .split('|')
                    .map(|c| c.trim().to_owned())
                    .collect();
                seps.push(
                    !cells.is_empty()
                        && cells.iter().all(|c| {
                            let c = c.trim_matches(':');
                            !c.is_empty() && c.chars().all(|x| x == '-')
                        }),
                );
                rows.push(cells);
                i += 1;
            }
            out.extend(table_visuals(&rows, &seps, width));
            continue;
        }
        if trimmed.is_empty() {
            out.push(VLine { spans: Vec::new(), kind: 1 });
            i += 1;
            continue;
        }
        let hashes = trimmed.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            let rest = trimmed[hashes..].trim_start();
            for wrapped in wrap_spans(&md_parse(rest, SpanStyle { heading: true, ..SpanStyle::default() }), width) {
                out.push(VLine { spans: wrapped, kind: 1 });
            }
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let mut spans = vec![Span { text: "│ ".to_owned(), style: dim }];
            spans.extend(md_parse(rest, SpanStyle { dim: true, ..SpanStyle::default() }));
            for wrapped in wrap_spans(&spans, width) {
                out.push(VLine { spans: wrapped, kind: 1 });
            }
            i += 1;
            continue;
        }
        let bullet_rest = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "));
        if let Some(rest) = bullet_rest {
            let mut spans = vec![Span { text: "• ".to_owned(), style: dim }];
            spans.extend(md_inline(rest));
            for wrapped in wrap_spans(&spans, width) {
                out.push(VLine { spans: wrapped, kind: 1 });
            }
            i += 1;
            continue;
        }
        let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 && trimmed[digits..].starts_with(". ") {
            let num = &trimmed[..digits];
            let rest = trimmed[digits + 2..].trim_start();
            let mut spans = vec![Span { text: format!("{num}. "), style: dim }];
            spans.extend(md_inline(rest));
            for wrapped in wrap_spans(&spans, width) {
                out.push(VLine { spans: wrapped, kind: 1 });
            }
            i += 1;
            continue;
        }
        for wrapped in wrap_spans(&md_inline(line), width) {
            out.push(VLine { spans: wrapped, kind: 1 });
        }
        i += 1;
    }
    if out.is_empty() {
        out.push(VLine { spans: Vec::new(), kind: 1 });
    }
    out
}

fn strip_prefix_spans(spans: &[Span], n: usize) -> Vec<Span> {
    let mut flat: Vec<(char, SpanStyle)> = Vec::new();
    for sp in spans {
        for ch in sp.text.chars() {
            flat.push((ch, sp.style));
        }
    }
    group_chars(&flat[flat.len().min(n)..])
}

type RenderStyle = (CtColor, CtColor, bool, bool, bool);

fn span_render_style(style: SpanStyle) -> RenderStyle {
    let fg = if style.heading {
        rgb(FG)
    } else if style.code {
        rgb(HIGHLIGHT)
    } else if style.dim {
        rgb(TEXT_SUB)
    } else if style.bold {
        rgb(FG)
    } else {
        rgb(TEXT_MAIN)
    };
    let bg = if style.code { rgb(SURFACE_2) } else { rgb(BG) };
    (fg, bg, style.bold || style.heading, style.italic, style.underline)
}

fn render_spans(
    out: &mut impl Write,
    spans: &[Span],
    forced: Option<RenderStyle>,
) -> Result<(), String> {
    for sp in spans {
        if sp.text.is_empty() {
            continue;
        }
        let (fg, bg, bold, italic, underlined) = forced.unwrap_or_else(|| span_render_style(sp.style));
        queue!(
            out,
            ResetColor,
            SetAttribute(Attribute::Reset),
            SetForegroundColor(fg),
            SetBackgroundColor(bg)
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
        queue!(out, Print(sp.text.as_str())).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Cached transcript rendering. The Markdown/wrap pass over every message
/// is the expensive part of a frame and a scroll re-shows the same lines,
/// so it is redone only when the transcript text or the render width
/// changes (checked with a cheap hash).
#[derive(Default)]
struct ChatRender {
    width: usize,
    key: u64,
    visual: Vec<VLine>,
    tool_states: Vec<(bool, bool)>,
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100_0000_01b3);
    }
}

/// Cheap fingerprint of everything that affects the transcript's visual
/// lines: the line texts, tool states, and the wrap width.
fn chat_key(app: &App, width: usize) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv(&mut h, &(width as u64).to_le_bytes());
    for line in &app.chat_lines {
        match line {
            ChatLine::User(t) => {
                fnv(&mut h, &[0]);
                fnv(&mut h, t.as_bytes());
            }
            ChatLine::Assistant(t) => {
                fnv(&mut h, &[1]);
                fnv(&mut h, t.as_bytes());
            }
            ChatLine::System(t) => {
                fnv(&mut h, &[2]);
                fnv(&mut h, t.as_bytes());
            }
            ChatLine::Thought(t) => {
                fnv(&mut h, &[3]);
                fnv(&mut h, t.as_bytes());
            }
            ChatLine::Reasoning(t) => {
                fnv(&mut h, &[6]);
                fnv(&mut h, t.as_bytes());
            }
            ChatLine::Meta(t) => {
                fnv(&mut h, &[5]);
                fnv(&mut h, t.as_bytes());
            }
            ChatLine::Tool { summary, running, failed, has_detail, .. } => {
                fnv(&mut h, &[4, *running as u8, *failed as u8, *has_detail as u8]);
                fnv(&mut h, summary.as_bytes());
            }
        }
    }
    h
}

/// Builds the transcript's visual lines: Markdown, wrapping, tool glyph
/// states. `tool_states` is parallel to the tool rows, in draw order.
fn chat_visuals(app: &App, w: usize) -> (Vec<VLine>, Vec<(bool, bool)>) {
    let mut visual: Vec<VLine> = Vec::new();
    let mut tool_states: Vec<(bool, bool)> = Vec::new();
    let plain = |text: String, kind: u8| VLine { spans: vec![Span::plain(&text)], kind };
    for line in &app.chat_lines {
        match line {
            ChatLine::User(t) => {
                for x in wrap_prefixed("❯ ", t, w) {
                    visual.push(plain(x, 0));
                }
            }
            ChatLine::Assistant(t) => visual.extend(assistant_visuals(t, w)),
            ChatLine::Thought(t) => {
                for x in wrap_prefixed("", t, w) {
                    visual.push(plain(x, 3));
                }
            }
            ChatLine::Reasoning(t) => {
                for x in wrap_prefixed("Reasoning: ", t, w) {
                    visual.push(plain(x, 6));
                }
            }
            ChatLine::Tool { summary, running, failed, has_detail, .. } => {
                tool_states.push((*running, *failed));
                let text = if *has_detail && !*running { format!("{summary} ▸") } else { summary.clone() };
                for x in wrap_prefixed("✓ ", &text, w) {
                    visual.push(plain(x, 4));
                }
            }
            ChatLine::Meta(t) => {
                for x in wrap_prefixed("", t, w) {
                    visual.push(plain(x, 5));
                }
            }
            ChatLine::System(t) => {
                for x in wrap_prefixed("· ", t, w) {
                    visual.push(plain(x, 2));
                }
            }
        }
        visual.push(VLine { spans: Vec::new(), kind: 2 });
    }
    (visual, tool_states)
}

/// Draws the Warp Agent CLI-style conversation timeline: user rows,
/// dim thought rows, checked tool steps, assistant prose (Markdown
/// rendered: bold/italic/code/headings/lists/tables), and a
/// `:: Ns · tokens` footer per turn.
fn draw_chat(
    out: &mut impl Write,
    app: &App,
    x0: u16,
    y0: u16,
    width: u16,
    height: u16,
) -> Result<(), String> {
    // No pre-fill pass: each visible row is painted exactly once below and
    // spans the full width, so the row is a single self-contained chunk
    // that `present` can replay on its own (a scroll rewrites transcript
    // rows and nothing else).
    let h = height as usize;
    // 2-column indent on both sides of the text.
    let w = (width as usize).saturating_sub(4).max(8);
    let text_x = x0 + 2;
    let gutter = " ".repeat(text_x.saturating_sub(x0) as usize);
    let edge = (width as usize).saturating_sub(w + gutter.chars().count());
    // Re-render the transcript only when its text or width changed: the
    // Markdown/wrap pass is the expensive part of a frame, and scrolling
    // re-shows exactly the same lines.
    let key = chat_key(app, w);
    {
        let mut cache = app.chat_cache.borrow_mut();
        if cache.width != w || cache.key != key {
            let (visual, tool_states) = chat_visuals(app, w);
            cache.width = w;
            cache.key = key;
            cache.visual = visual;
            cache.tool_states = tool_states;
        }
    }
    let cache = app.chat_cache.borrow();
    // The live "Working…"/"Thought for Ns" row (spinner + clock change
    // every frame) and the empty-transcript hint are not cached.
    let plain = |text: String, kind: u8| VLine { spans: vec![Span::plain(&text)], kind };
    let tail: Option<VLine> = if app.backend_busy {
        let live_usage = usage_suffix(app.turn_input, app.turn_output, app.turn_reasoning, app.turn_cache, app.turn_tokens);
        let live_tokens = if live_usage.is_empty() { String::new() } else { format!(" · {live_usage}") };
        Some(match app.thought_start {
            Some(start) => plain(format!("{} Thought for {}s…{live_tokens}", app.spinner(), start.elapsed().as_secs()), 3),
            None => plain(format!("{} Working…{live_tokens}", app.spinner()), 3),
        })
    } else if cache.visual.is_empty() {
        Some(plain("Ask the agent in the prompt box below.".to_owned(), 2))
    } else {
        None
    };
    let stream_len = cache.visual.len();
    let total = stream_len + usize::from(tail.is_some());
    // Remember the real scroll range so the wheel cannot scroll past the
    // top of the transcript into blank space.
    let max = total.saturating_sub(h);
    app.chat_max.set(max);
    // The transcript may have shrunk (/clear, /new): keep the viewport
    // inside it rather than showing blank rows.
    let start = total.saturating_sub(h + app.chat_scroll.min(max));
    let mut tool_idx = cache.visual[..start.min(stream_len)]
        .iter()
        .filter(|v| v.kind == 4 && vtext(v).starts_with("✓ "))
        .count();
    let dim_forced: RenderStyle = (rgb(TEXT_SUB), rgb(BG), false, false, false);
    for row in 0..h {
        let y = y0 + row as u16;
        let idx = start + row;
        let v = if idx < stream_len {
            cache.visual.get(idx)
        } else if idx == stream_len {
            tail.as_ref()
        } else {
            None
        };
        let Some(v) = v else {
            // Below the transcript: paint a blank row so text from a
            // longer previous frame (a shrinking transcript) is erased.
            queue!(
                out,
                cursor::MoveTo(x0, y),
                ResetColor,
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(rgb(BG)),
                Print(" ".repeat(width as usize))
            )
            .map_err(|e| e.to_string())?;
            continue;
        };
        // One chunk per row: indent, text, padding — the cursor simply
        // continues from the indent, so the whole row is a single replayable
        // write starting at column 0.
        queue!(
            out,
            cursor::MoveTo(x0, y),
            ResetColor,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(rgb(BG)),
            Print(gutter.as_str())
        )
        .map_err(|e| e.to_string())?;
        match v.kind {
            0 => {
                let text = vtext(v);
                if let Some(rest) = text.strip_prefix("❯ ") {
                    let _ = rest;
                    queue!(
                        out,
                        ResetColor,
                        SetAttribute(Attribute::Reset),
                        SetAttribute(Attribute::Bold),
                        SetForegroundColor(rgb(BLOCK_RUNNING)),
                        SetBackgroundColor(rgb(BG)),
                        Print("❯ ")
                    )
                    .map_err(|e| e.to_string())?;
                    render_spans(out, &strip_prefix_spans(&v.spans, 2), Some((rgb(FG), rgb(BG), true, false, false)))?;
                } else {
                    render_spans(out, &v.spans, Some((rgb(FG), rgb(BG), true, false, false)))?;
                }
            }
            4 => {
                let text = vtext(v);
                if text.starts_with("✓ ") {
                    let (running, failed) = cache.tool_states.get(tool_idx).copied().unwrap_or((false, false));
                    tool_idx += 1;
                    let (glyph, gcolor) = if failed {
                        ("✗", rgb(ERROR))
                    } else if running {
                        ("⠙", rgb(TEXT_SUB))
                    } else {
                        ("✓", rgb(SUCCESS))
                    };
                    queue!(
                        out,
                        ResetColor,
                        SetAttribute(Attribute::Reset),
                        SetForegroundColor(gcolor),
                        SetBackgroundColor(rgb(BG)),
                        Print(glyph),
                        Print(" ")
                    )
                    .map_err(|e| e.to_string())?;
                    render_spans(out, &strip_prefix_spans(&v.spans, 2), Some((rgb(TEXT_MAIN), rgb(BG), false, false, false)))?;
                } else {
                    render_spans(out, &v.spans, Some((rgb(TEXT_MAIN), rgb(BG), false, false, false)))?;
                }
            }
            1 => render_spans(out, &v.spans, None)?,
            6 => render_spans(out, &v.spans, Some((rgb(TEXT_SUB), rgb(BG), false, true, false)))?,
            _ => render_spans(out, &v.spans, Some(dim_forced))?,
        }
        // Pad the row to the full width: `present` rewrites a row only
        // when it changes, so a shorter line has to erase its own tail
        // (the pre-fill pass that used to do this was a second full
        // repaint of every row on every frame).
        let used: usize = v.spans.iter().map(|s| s.text.chars().count()).sum::<usize>().min(w);
        let pad = (w - used) + edge;
        if pad > 0 {
            queue!(
                out,
                ResetColor,
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(rgb(BG)),
                Print(" ".repeat(pad))
            )
            .map_err(|e| e.to_string())?;
        }
        queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
    }
    Ok(())
}
fn draw(app: &App, out: &mut impl Write) -> Result<(), String> {
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    let crows = content_rows(rows);
    let (left_w, right_w) = content_layout(cols, app.split_shown());

    // No Clear(All) here: clearing the whole screen every frame and then
    // repainting is what made the UI blink/flicker while working. Every
    // region below paints its own background instead (header, content
    // rect, prompt rows, footer), and `present` only writes the regions
    // that actually changed. The cursor is hidden once at startup.
    queue!(
        out,
        SetBackgroundColor(rgb(BG)),
        SetForegroundColor(rgb(FG))
    )
    .map_err(|e| e.to_string())?;

    // Header: a plain surface_1 bar. No tab strip — the terminal runs a
    // single shell and a single agent view, not tabs.
    queue!(
        out,
        cursor::MoveTo(0, 0),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetBackgroundColor(rgb(SURFACE_1)),
        Print(" ".repeat(cols as usize)),
        cursor::MoveTo(1, 0),
        SetForegroundColor(rgb(TEXT_SUB)),
        Print(if app.agent_view() { "warp · agent" } else { "warp · shell" })
    )
    .map_err(|e| e.to_string())?;
    let header_hint = if app.agent_view() { "F2 shell view" } else { "F2 agent view" };
    let hw = header_hint.chars().count() as u16;
    if cols > hw + 2 {
        queue!(
            out,
            cursor::MoveTo(cols - hw - 1, 0),
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(rgb(SURFACE_1)),
            SetForegroundColor(rgb(TEXT_HINT)),
            Print(header_hint)
        )
        .map_err(|e| e.to_string())?;
    }
    queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;

    // Paint the full content rectangle with the theme background first,
    // so switching views (shell <-> agent) never leaves stale rows at the
    // edges the panes themselves don't repaint. The agent view paints
    // every content row in full by itself (`draw_chat`), so it does not
    // need this second pass — skipping it keeps a scroll from rewriting
    // each transcript row twice.
    if !app.agent_view() {
        queue!(
            out,
            ResetColor,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(rgb(BG))
        )
        .map_err(|e| e.to_string())?;
        for row in 0..crows {
            queue!(
                out,
                cursor::MoveTo(0, header_height() + row),
                Print(" ".repeat(cols as usize))
            )
            .map_err(|e| e.to_string())?;
        }
    }

    // Agent view takes the whole content area (Warp Agent CLI style);
    // otherwise the shell tab fills it, with the split agent shell right.
    if app.agent_view() {
        draw_chat(out, app, 0, header_height(), cols, crows)?;
    } else {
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
        if app.split_shown() {
            let sep_x = left_w;
            for row in 0..crows {
                queue!(
                    out,
                    cursor::MoveTo(sep_x, header_height() + row),
                    ResetColor,
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(rgb(BLOCK_IDLE)),
                    SetBackgroundColor(rgb(BG)),
                    Print("│")
                )
                .map_err(|e| e.to_string())?;
            }
            if let Some(agent) = &app.agent {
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
    }
    // Prompt box: bordered rich input at the bottom (Warp Agent CLI-like).
    // The prompt box starts focused (Esc toggles shell typing); Enter
    // sends to the agent, `!cmd` runs in the
    // shell tab as a slate chip, `/commands` run locally.
    let box_y = rows.saturating_sub(1 + prompt_height());
    let box_x: u16 = 2;
    let box_w: u16 = cols.saturating_sub(4).max(8);
    let inner_w = box_w.saturating_sub(2) as usize;
    let text_x = box_x + 4; // border + space + "> "
    let avail = (box_w as usize).saturating_sub(6).max(1);
    let shell_line = prompt_is_shell(&app.prompt, app.shell_mode);
    // Paint the prompt rows' background (the box only covers the middle);
    // previously the per-frame Clear(All) handled this.
    for r in 0..prompt_height() {
        queue!(
            out,
            cursor::MoveTo(0, box_y + r),
            ResetColor,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(rgb(BG)),
            Print(" ".repeat(cols as usize))
        )
        .map_err(|e| e.to_string())?;
    }
    // Completion picker floating above the box (Warp file/command picker):
    // selected row is a lavender wash with near-black text, kind column
    // right-aligned, other rows on surface_1.
    if let Some(comp) = &app.completion {
        let n = comp.items.len().min(8) as u16;
        let start_y = box_y.saturating_sub(n).max(header_height());
        for (idx, item) in comp.items.iter().take(8).enumerate() {
            let y = start_y + idx as u16;
            let selected = idx == comp.selected;
            let (row_bg, row_fg) = if selected {
                (rgb(HIGHLIGHT), rgb(HIGHLIGHT_FG))
            } else {
                (rgb(SURFACE_1), rgb(TEXT_MAIN))
            };
            queue!(
                out,
                cursor::MoveTo(box_x, y),
                ResetColor,
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(row_bg),
                Print(" ".repeat(box_w as usize)),
                cursor::MoveTo(box_x + 1, y)
            )
            .map_err(|e| e.to_string())?;
            if selected {
                queue!(out, SetAttribute(Attribute::Bold)).map_err(|e| e.to_string())?;
            }
            queue!(out, SetForegroundColor(row_fg), Print(item.label.chars().take(box_w.saturating_sub(10) as usize).collect::<String>().as_str()))
                .map_err(|e| e.to_string())?;
            let kind = &item.kind_label;
            let kx = box_x + box_w.saturating_sub(1 + kind.chars().count() as u16 + 1);
            queue!(
                out,
                cursor::MoveTo(kx, y),
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(row_bg),
                SetForegroundColor(if selected { rgb(HIGHLIGHT_FG) } else { rgb(TEXT_HINT) }),
                Print(kind.as_str())
            )
            .map_err(|e| e.to_string())?;
        }
        queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
    }
    let top = format!("┌{}┐", "─".repeat(inner_w));
    let bottom = format!("└{}┘", "─".repeat(inner_w));
    // Focused: accent border; a `!` shell line turns the border green.
    let border_color = if shell_line && !app.prompt.is_empty() {
        rgb(SUCCESS)
    } else if app.prompt_focus {
        rgb(ACCENT)
    } else {
        rgb(BORDER)
    };
    queue!(
        out,
        cursor::MoveTo(box_x, box_y),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(border_color),
        SetBackgroundColor(rgb(SURFACE_1)),
        Print(top.as_str())
    )
    .map_err(|e| e.to_string())?;
    // Middle row: fill, left border, ">", text/placeholder, right border.
    queue!(
        out,
        cursor::MoveTo(box_x + 1, box_y + 1),
        SetBackgroundColor(rgb(SURFACE_1)),
        Print(" ".repeat(inner_w))
    )
    .map_err(|e| e.to_string())?;
    queue!(
        out,
        cursor::MoveTo(box_x, box_y + 1),
        SetForegroundColor(border_color),
        Print("│"),
        cursor::MoveTo(box_x + 2, box_y + 1),
        SetForegroundColor(rgb(if shell_line {
            SUCCESS
        } else if app.prompt_focus {
            ACCENT
        } else {
            TEXT_SUB
        })),
        Print(">")
    )
    .map_err(|e| e.to_string())?;
    let total_chars = app.prompt.chars().count();
    let (win_start, win_end) = prompt_window(total_chars, app.prompt_cursor, avail);
    if app.prompt.is_empty() {
        let placeholder = if app.shell_mode {
            "Run a shell command… Enter runs it here"
        } else {
            "Ask anything…  @ files · / commands · ! shell"
        };
        queue!(
            out,
            cursor::MoveTo(text_x, box_y + 1),
            SetForegroundColor(rgb(TEXT_HINT)),
            Print(placeholder.chars().take(avail).collect::<String>().as_str())
        )
        .map_err(|e| e.to_string())?;
    } else {
        // Rich segments: `!` shell chip, `/command`, `@mentions`.
        let ranges = prompt_ranges(&app.prompt);
        let chars: Vec<char> = app.prompt.chars().collect();
        let style_of = |idx: usize| -> (CtColor, CtColor, bool) {
            if ranges.shell_from.is_some_and(|f| idx >= f) {
                let bang = ranges.shell_from == Some(idx);
                (rgb(if bang { SUCCESS } else { FG }), rgb(CHIP_BG), bang)
            } else if ranges.slash.is_some_and(|(a, b)| idx >= a && idx < b) {
                (rgb(ACCENT), rgb(SURFACE_1), true)
            } else if ranges.mentions.iter().any(|&(a, b)| idx >= a && idx < b) {
                (rgb(HIGHLIGHT), rgb(SURFACE_1), false)
            } else {
                (rgb(FG), rgb(SURFACE_1), false)
            }
        };
        let mut run_style: Option<(CtColor, CtColor, bool)> = None;
        let mut run_text = String::new();
        queue!(out, cursor::MoveTo(text_x, box_y + 1)).map_err(|e| e.to_string())?;
        for idx in win_start..win_end {
            let st = style_of(idx);
            if run_style != Some(st) {
                if let Some(prev) = run_style {
                    if !run_text.is_empty() {
                        queue!(out, ResetColor, SetAttribute(Attribute::Reset), SetForegroundColor(prev.0), SetBackgroundColor(prev.1)).map_err(|e| e.to_string())?;
                        if prev.2 { queue!(out, SetAttribute(Attribute::Bold)).map_err(|e| e.to_string())?; }
                        queue!(out, Print(run_text.as_str())).map_err(|e| e.to_string())?;
                        run_text.clear();
                    }
                }
                run_style = Some(st);
            }
            run_text.push(chars[idx]);
        }
        if let Some(prev) = run_style {
            if !run_text.is_empty() {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset), SetForegroundColor(prev.0), SetBackgroundColor(prev.1)).map_err(|e| e.to_string())?;
                if prev.2 { queue!(out, SetAttribute(Attribute::Bold)).map_err(|e| e.to_string())?; }
                queue!(out, Print(run_text.as_str())).map_err(|e| e.to_string())?;
            }
        }    }
    queue!(
        out,
        cursor::MoveTo(box_x + box_w - 1, box_y + 1),
        SetForegroundColor(border_color),
        SetBackgroundColor(rgb(SURFACE_1)),
        Print("│"),
        cursor::MoveTo(box_x, box_y + 2),
        Print(bottom.as_str()),
        ResetColor,
        SetAttribute(Attribute::Reset)
    )
    .map_err(|e| e.to_string())?;
    // Status line under the box: mode + cwd/branch left (green `Shell
    // mode` / accent `Agent mode`, like Warp), contextual hints right.
    let (mode_label, mode_color) = if shell_line {
        ("Shell mode", rgb(SUCCESS))
    } else {
        ("Agent mode", rgb(ACCENT))
    };
    let mut mid = format!(" {} ⊢ {}  ", app.status_cwd, app.status_branch);
    if app.backend_busy {
        let secs = app.turn_start.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        mid.push_str(&format!("· {} {}s ", app.spinner(), secs));
        let live_usage = usage_suffix(app.turn_input, app.turn_output, app.turn_reasoning, app.turn_cache, app.turn_tokens);
        if !live_usage.is_empty() {
            mid.push_str(&format!("· {live_usage} "));
        }
    }
    let hints: &str = if app.completion.is_some() {
        "↑↓ navigate · Tab complete · Enter accept · Esc dismiss"
    } else if app.prompt_focus {
        "Enter send · ! shell · @ files · / commands · Esc shell · Ctrl+D exit"
    } else if app.agent_view() {
        "PgUp/PgDn scroll · F2 shell view · Esc shell"
    } else {
        "Esc prompt · F2 agent · Ctrl+D exit"
    };
    let left = format!("{mode_label}{mid}");
    let left_len = left.chars().count();
    let hints_len = hints.chars().count();
    let cols_usize = cols as usize;
    let show_hints = left_len + hints_len + 1 <= cols_usize;
    let pad = if show_hints { cols_usize - left_len - hints_len } else { 0 };
    let shown_left: String = left.chars().take(cols_usize).collect();
    let (mode_part, rest_part) = shown_left.split_at(mode_label.len().min(shown_left.len()));
    queue!(
        out,
        cursor::MoveTo(0, rows.saturating_sub(1)),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetBackgroundColor(rgb(SURFACE_1)),
        Print(" ".repeat(cols as usize)),
        cursor::MoveTo(0, rows.saturating_sub(1)),
        SetForegroundColor(mode_color),
        SetAttribute(Attribute::Bold),
        Print(mode_part),
        SetAttribute(Attribute::Reset),
        SetBackgroundColor(rgb(SURFACE_1)),
        SetForegroundColor(rgb(TEXT_SUB)),
        Print(rest_part),
        Print(" ".repeat(pad))
    )
    .map_err(|e| e.to_string())?;
    if show_hints {
        queue!(out, SetForegroundColor(rgb(TEXT_HINT)), Print(hints)).map_err(|e| e.to_string())?;
    }
    queue!(out, ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;

    // Cursor: prompt box when focused, hidden in the agent view, else the
    // focused pane's VT cursor.
    if app.prompt_focus {
        let cx = (text_x as usize + app.prompt_cursor.saturating_sub(win_start).min(avail))
            .min((box_x + box_w.saturating_sub(2)) as usize) as u16;
        queue!(out, cursor::MoveTo(cx, box_y + 1), cursor::Show).map_err(|e| e.to_string())?;
    } else if app.agent_view() {
        queue!(out, cursor::Hide).map_err(|e| e.to_string())?;
    } else if let Some(tab) = app.focused() {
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
    fn opencode_candidate_preference() {
        #[cfg(windows)]
        {
            use std::path::PathBuf;
            // .ps1 / extensionless shims are unspawnable: skipped.
            let cands = vec![
                PathBuf::from(r"C:\npm\opencode.ps1"),
                PathBuf::from(r"C:\npm\opencode"),
                PathBuf::from(r"C:\npm\opencode.cmd"),
            ];
            assert_eq!(prefer_opencode(&cands), Some(PathBuf::from(r"C:\npm\opencode.cmd")));
            // A real .exe beats shims regardless of order.
            let cands2 = vec![
                PathBuf::from(r"C:\npm\opencode.cmd"),
                PathBuf::from(r"C:\tools\opencode.exe"),
            ];
            assert_eq!(prefer_opencode(&cands2), Some(PathBuf::from(r"C:\tools\opencode.exe")));
            // npm shim resolves to the real binary it wraps.
            let dir = std::env::temp_dir().join(format!("warp-nano-npm-{}", std::process::id()));
            let real = dir.join("node_modules/@opencode/cli/bin/opencode.exe");
            std::fs::create_dir_all(real.parent().unwrap()).unwrap();
            std::fs::write(&real, b"x").unwrap();
            let cands3 = vec![dir.join("opencode.cmd")];
            assert_eq!(prefer_opencode(&cands3), Some(real));
            let _ = std::fs::remove_dir_all(&dir);
            assert!(is_batch_shim(r"C:\npm\opencode.CMD"));
            assert!(!is_batch_shim("opencode.exe"));
        }
        #[cfg(not(windows))]
        {
            let cands = vec![std::path::PathBuf::from("/opt/bin/opencode")];
            assert_eq!(prefer_opencode(&cands), cands.first().cloned());
        }
    }

    #[test]
    fn opencode_resolution_finds_installed_binary() {
        // On a machine with OpenCode installed (where/which/PATH or a
        // well-known location), resolution must find a real file rather
        // than falling back to the unspawnable bare shim name.
        if opencode_candidates().is_empty() {
            return; // not installed here; resolution falls back gracefully
        }
        let bin = resolve_opencode_bin();
        assert!(std::path::Path::new(&bin).is_file(), "resolved non-file: {bin}");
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
        assert!(e.iter().any(|x| matches!(x, ChatEvent::Text { text, .. } if text == "Hi there!")));
        // Bare tool_use (no state): a running tool named by the tool.
        let e = parse_opencode_events(
            r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"bash"}}"#,
        );
        assert!(e.iter().any(|x| matches!(x, ChatEvent::Tool(t) if t.summary == "Ran a command" && t.running && t.id == "bash")));
        // Warp-style summaries from state.input, completed with output.
        let e = parse_opencode_events(
            r#"{"type":"tool_use","part":{"type":"tool","tool":"grep","callID":"c1","state":{"status":"completed","input":{"pattern":"CLI_AGENT","path":"/proj/warp"},"output":"Found 12 matches"}}}"#,
        );
        assert!(e.iter().any(|x| matches!(x, ChatEvent::Tool(t) if !t.running && !t.failed && t.has_detail && t.id == "c1" && t.summary.contains("Grepped for CLI_AGENT") && t.summary.contains("12 matching files"))), "{e:?}");
        let e = parse_opencode_events(
            r#"{"type":"tool_use","part":{"type":"tool","tool":"bash","callID":"c2","state":{"status":"completed","input":{"command":"nl -ba PRODUCT.md"},"output":"1 x"}}}"#,
        );
        assert!(e.iter().any(|x| matches!(x, ChatEvent::Tool(t) if t.summary == "Ran `nl -ba PRODUCT.md`")));
        let e = parse_opencode_events(
            r#"{"type":"tool_use","part":{"type":"tool","tool":"read","callID":"c3","state":{"status":"running","input":{"filePath":"/a/b/input.rs"}}}}"#,
        );
        assert!(e.iter().any(|x| matches!(x, ChatEvent::Tool(t) if t.running && t.summary == "Read input.rs")));
        let e = parse_opencode_events(r#"{"type":"error","sessionID":"ses_1","error":{"name":"Unknown","data":{"message":"boom"}}}"#);
        assert!(e.iter().any(|x| matches!(x, ChatEvent::System(s) if s.contains("boom"))));
        assert!(parse_opencode_events("not json").is_empty());
        assert!(parse_opencode_events(r#"{"type":"step_finish","part":{"type":"step-finish"}}"#).is_empty());
        // Usage from step_finish tokens/cost: exact sum of every
        // category (input+output+reasoning+cache.read+cache.write) —
        // the shape verified live against opencode v2.5 (no `total`).
        let e = parse_opencode_events(
            r#"{"type":"step_finish","part":{"type":"step-finish","tokens":{"input":100,"output":240,"reasoning":10,"cache":{"read":5,"write":1}},"cost":0.01}}"#,
        );
        assert!(e.contains(&ChatEvent::Usage { input: 100, output: 240, reasoning: 10, cache: 6, total: 356, cost: 0.01 }), "{e:?}");
        // A future `total` field, when present, wins.
        let e = parse_opencode_events(
            r#"{"type":"step_finish","part":{"type":"step-finish","tokens":{"total":999,"input":100,"output":240},"cost":0}}"#,
        );
        assert!(e.contains(&ChatEvent::Usage { input: 100, output: 240, reasoning: 0, cache: 0, total: 999, cost: 0.0 }), "{e:?}");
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
    fn vt_colors_map_through_og_warp_palette() {
        // Indexed ANSI 0..=15 -> OG Warp Dark palette; default -> theme fg/bg.
        assert_eq!(fg_color(VtColor::Idx(1)), rgb((0xFF, 0x82, 0x72)));
        assert_eq!(bg_color(VtColor::Idx(9)), rgb((0xFF, 0xC4, 0xBD)));
        assert_eq!(fg_color(VtColor::Default), rgb(FG));
        assert_eq!(bg_color(VtColor::Default), rgb(BG));
        // 256-color indexes fall back to the host palette untouched.
        assert_eq!(fg_color(VtColor::Idx(200)), CtColor::AnsiValue(200));
        assert_eq!(fg_color(VtColor::Rgb(1, 2, 3)), CtColor::Rgb { r: 1, g: 2, b: 3 });
    }

    #[test]
    fn draw_uses_og_warp_chrome_colors() {
        // Real PTY shell tab (pwsh/powershell/cmd or $SHELL/sh), parser fed
        // deterministic bytes: an ANSI red line, drawn into a buffer.
        let (tx, _rx) = channel();
        let mut tab = ShellTab::spawn(1, 40, 6, &tx).expect("spawn shell tab");
        tab.parser.process(b"\x1b[31mRED\x1b[0m\r\n$ ls\r\n");
        let (chat_tx, chat_rx) = channel();
        let app = App {
            tabs: vec![tab],
            active: 0,
            agent: None,
            agent_focus: false,
            prompt: String::new(),
            prompt_cursor: 0,
            prompt_focus: false,
            prompt_history: Vec::new(),
            history_idx: None,
            history_stash: String::new(),
            completion: None,
            shell_mode: false,
            file_index: vec!["PRODUCT.md".into(), "TECH.md".into()],
            agent_label: "opencode".into(),
            status_cwd: "~".into(),
            status_branch: "-".into(),
            home_lines: Vec::new(),
            chat_active: false,
            chat_visible: true,
            chat_lines: Vec::new(),
            chat_scroll: 0,
            chat_max: std::cell::Cell::new(0),
            chat_cache: std::cell::RefCell::new(ChatRender::default()),
            last_text_id: None,
        last_reasoning_id: None,
            backend_busy: false,
            turn_start: None,
            thought_start: None,
            turn_tokens: 0,
            turn_input: 0,
            turn_output: 0,
            turn_reasoning: 0,
            turn_cache: 0,
            turn_cost: 0.0,
            opencode_session: None,
            chat_tx,
            chat_rx,
            rx: _rx,
            next_id: 2,
        };
        let mut out: Vec<u8> = Vec::new();
        draw(&app, &mut out).expect("draw");
        let s = String::from_utf8_lossy(&out);
        // Pane: OG red for `31m`, theme bg fills.
        assert!(s.contains("38;2;255;130;114"), "og ansi red:\n{s}");
        assert!(s.contains("48;2;5;5;5"), "og bg #050505:\n{s}");
        // Header strip + footer/prompt surface_1. No tab strip: the
        // header is a plain bar with a title, never tab pills.
        assert!(s.contains("48;2;17;17;17"), "surface_1 header/footer:\n{s}");
        assert!(s.contains("warp · shell"), "header title:\n{s}");
        assert!(!s.contains("PowerShell "), "no tab pills:\n{s}");
        // Running block bar takes the theme accent (last prompt block).
        assert!(s.contains("38;2;25;170;216"), "accent #19AAD8 running block:\n{s}");
        // No full-screen clear per frame (ESC[2J): repainting regions
        // instead is what stops the blink/flicker while working.
        assert!(!s.contains("\u{1b}[2J"), "frame must not Clear(All):\n{s}");
    }


    #[test]
    fn ctrl_d_exits_from_any_focus() {
        let (tx, rx2) = channel();
        let tab = ShellTab::spawn(1, 40, 6, &tx).expect("spawn shell tab");
        let (chat_tx, chat_rx) = channel();
        let mut app = App {
            tabs: vec![tab],
            active: 0,
            agent: None,
            agent_focus: false,
            prompt: "hello".into(),
            prompt_cursor: 5,
            prompt_focus: false,
            last_text_id: None,
        last_reasoning_id: None,
            prompt_history: Vec::new(),
            history_idx: None,
            history_stash: String::new(),
            completion: None,
            shell_mode: false,
            file_index: Vec::new(),
            agent_label: "opencode".into(),
            status_cwd: "~".into(),
            status_branch: "-".into(),
            home_lines: Vec::new(),
            chat_active: true,
            chat_visible: true,
            chat_lines: Vec::new(),
            chat_scroll: 0,
            chat_max: std::cell::Cell::new(0),
            chat_cache: std::cell::RefCell::new(ChatRender::default()),
            backend_busy: false,
            turn_start: None,
            thought_start: None,
            turn_tokens: 0,
            turn_input: 0,
            turn_output: 0,
            turn_reasoning: 0,
            turn_cache: 0,
            turn_cost: 0.0,
            opencode_session: None,
            chat_tx,
            chat_rx,
            rx: rx2,
            next_id: 2,
        };
        let d = key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        // Shell focus (agent view shown): Ctrl+D quits the terminal.
        assert!(handle_key(&mut app, &tx, &d));
        // Prompt focus: still quits (does not edit/delete).
        app.prompt_focus = true;
        assert!(handle_key(&mut app, &tx, &d));
        // Plain `d` typing is unaffected.
        assert!(!handle_key(&mut app, &tx, &key(KeyCode::Char('d'), KeyModifiers::NONE)) || app.prompt.contains("hellod"));
    }

    #[test]
    fn markdown_inline_spans() {
        // Bold wrapping code (the screenshot case: **6 commits on `main`**).
        let spans = md_inline("**6 commits on `main`**, latest:");
        assert!(spans.iter().any(|s| s.text.contains("6 commits on") && s.style.bold), "{spans:?}");
        assert!(spans.iter().any(|s| s.text == "main" && s.style.bold && s.style.code), "{spans:?}");
        assert!(spans.iter().all(|s| !s.text.contains('*') && !s.text.contains('`')), "{spans:?}");
        let spans = md_inline("a *little* [link](https://x.dev) end");
        assert!(spans.iter().any(|s| s.text == "little" && s.style.italic), "{spans:?}");
        assert!(spans.iter().any(|s| s.text == "link" && s.style.underline), "{spans:?}");
        // Unclosed markers stay literal.
        let spans = md_inline("2 * 3 = 6");
        assert!(spans.iter().map(|s| s.text.as_str()).collect::<String>().contains("2 * 3 = 6"));
    }

    #[test]
    fn markdown_block_visuals() {
        let text = "### Current state\n\n- **Working tree** is dirty\n1. Commit first\n`src/term.rs` | 250\n\n| File | Lines |\n|---|---|\n| src/term.rs | 250 |\n\n```\nlet x = 1;\n```\n\n> quoted words";
        let vs = assistant_visuals(text, 60);
        let joined: Vec<String> = vs.iter().map(vtext).collect();
        let all = joined.join("\n");
        assert!(all.contains("Current state") && !all.contains("###"), "{all}");
        assert!(vs.iter().any(|v| vtext(v).starts_with("• ") && v.spans.iter().any(|s| s.style.bold && s.text.contains("Working tree"))), "{all}");
        assert!(vs.iter().any(|v| vtext(v).starts_with("1. ")), "{all}");
        assert!(all.contains("File") && all.contains("src/term.rs"), "{all}");
        assert!(vs.iter().any(|v| vtext(v).contains("──")), "table separator row:\n{all}");
        assert!(!all.contains("```") && all.contains("let x = 1;"), "{all}");
        assert!(vs.iter().any(|v| vtext(v).starts_with("│ ")), "quote:\n{all}");
        // Heading spans are flagged heading; fence content is code-styled.
        assert!(vs.iter().flat_map(|v| &v.spans).any(|s| s.style.heading));
        assert!(vs.iter().flat_map(|v| &v.spans).any(|s| s.style.code && s.text.contains("let x")));
    }

    #[test]
    fn reasoning_event_parsing() {
        // Backends that emit plaintext reasoning parts (some providers).
        let e = parse_opencode_events(
            r#"{"type":"reasoning","part":{"id":"prt_r1","type":"reasoning","text":"The ball is x, so 2x = 0.10."}}"#,
        );
        assert!(e.iter().any(|x| matches!(x, ChatEvent::Reasoning { id, text } if id == "prt_r1" && text.contains("2x = 0.10"))), "{e:?}");
    }

    #[test]
    fn mouse_wheel_scrolls_chat() {
        let (tx, rx2) = channel();
        let tab = ShellTab::spawn(1, 40, 6, &tx).expect("spawn shell tab");
        let (chat_tx, chat_rx) = channel();
        let mut app = App {
            tabs: vec![tab],
            active: 0,
            agent: None,
            agent_focus: false,
            prompt: String::new(),
            prompt_cursor: 0,
            prompt_focus: true,
            prompt_history: Vec::new(),
            history_idx: None,
            history_stash: String::new(),
            completion: None,
            shell_mode: false,
            file_index: Vec::new(),
            agent_label: "opencode".into(),
            status_cwd: "~".into(),
            status_branch: "-".into(),
            home_lines: Vec::new(),
            chat_active: true,
            chat_visible: true,
            chat_lines: (0..50).map(|i| ChatLine::System(format!("line {i}"))).collect(),
            chat_scroll: 0,
            chat_max: std::cell::Cell::new(0),
            chat_cache: std::cell::RefCell::new(ChatRender::default()),
            last_text_id: None,
        last_reasoning_id: None,
            backend_busy: false,
            turn_start: None,
            thought_start: None,
            turn_tokens: 0,
            turn_input: 0,
            turn_output: 0,
            turn_reasoning: 0,
            turn_cache: 0,
            turn_cost: 0.0,
            opencode_session: None,
            chat_tx,
            chat_rx,
            rx: rx2,
            next_id: 2,
        };
        // `draw_chat` records the real scroll range; stand in for a drawn
        // frame here (50 system lines + the blank separator row each).
        app.chat_max.set(100);
        let up = MouseEvent { kind: MouseEventKind::ScrollUp, column: 5, row: 5, modifiers: KeyModifiers::NONE };
        let down = MouseEvent { kind: MouseEventKind::ScrollDown, column: 5, row: 5, modifiers: KeyModifiers::NONE };
        assert!(handle_mouse(&mut app, &up));
        assert_eq!(app.chat_scroll, 3);
        assert!(handle_mouse(&mut app, &up));
        assert_eq!(app.chat_scroll, 6);
        assert!(handle_mouse(&mut app, &down));
        assert_eq!(app.chat_scroll, 3);
        assert!(handle_mouse(&mut app, &down));
        assert_eq!(app.chat_scroll, 0);
        // At the bottom, wheel-down changes nothing (no repaint), and
        // mere mouse movement never counts as a scroll change — both
        // used to trigger full-screen repaints (the scroll flicker).
        assert!(!handle_mouse(&mut app, &down));
        let moved = MouseEvent { kind: MouseEventKind::Moved, column: 5, row: 5, modifiers: KeyModifiers::NONE };
        assert!(!handle_mouse(&mut app, &moved));
        assert_eq!(app.chat_scroll, 0);
    }

    #[test]
    fn no_tabs_and_no_tab_keys() {
        // One shell, one terminal: Ctrl+T / Ctrl+W / Alt+1-9 are not tab
        // bindings anymore (Ctrl+W is ordinary shell input, Ctrl+D exits).
        let (tx, rx) = channel();
        let tab = ShellTab::spawn(1, 40, 6, &tx).expect("spawn shell tab");
        let (chat_tx, chat_rx) = channel();
        let mut app = App {
            tabs: vec![tab],
            active: 0,
            agent: None,
            agent_focus: false,
            prompt: String::new(),
            prompt_cursor: 0,
            prompt_focus: false,
            prompt_history: Vec::new(),
            history_idx: None,
            history_stash: String::new(),
            completion: None,
            shell_mode: false,
            file_index: Vec::new(),
            agent_label: "opencode".into(),
            status_cwd: "~".into(),
            status_branch: "-".into(),
            home_lines: Vec::new(),
            chat_active: false,
            chat_visible: true,
            chat_lines: Vec::new(),
            chat_scroll: 0,
            chat_max: std::cell::Cell::new(0),
            chat_cache: std::cell::RefCell::new(ChatRender::default()),
            last_text_id: None,
            last_reasoning_id: None,
            backend_busy: false,
            turn_start: None,
            thought_start: None,
            turn_tokens: 0,
            turn_input: 0,
            turn_output: 0,
            turn_reasoning: 0,
            turn_cache: 0,
            turn_cost: 0.0,
            opencode_session: None,
            chat_tx,
            chat_rx,
            rx,
            next_id: 2,
        };
        assert_eq!(app.tabs.len(), 1);
        assert!(!handle_key(&mut app, &tx, &key(KeyCode::Char('t'), KeyModifiers::CONTROL)));
        assert_eq!(app.tabs.len(), 1, "Ctrl+T no longer opens a tab");
        assert!(!handle_key(&mut app, &tx, &key(KeyCode::Char('1'), KeyModifiers::ALT)));
        assert_eq!(app.active, 0, "Alt+1 no longer switches tabs");
        assert!(!handle_key(&mut app, &tx, &key(KeyCode::Char('w'), KeyModifiers::CONTROL)));
        assert_eq!(app.tabs.len(), 1, "Ctrl+W no longer closes a tab");
        // F2 always toggles the one agent view, never spawns a pane.
        assert!(!handle_key(&mut app, &tx, &key(KeyCode::F(2), KeyModifiers::NONE)));
        assert!(app.agent_view());
        assert!(app.agent.is_none());
        assert!(!handle_key(&mut app, &tx, &key(KeyCode::F(2), KeyModifiers::NONE)));
        assert!(!app.agent_view());
        // The header has no tab strip.
        let mut out: Vec<u8> = Vec::new();
        draw(&app, &mut out).expect("draw");
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("warp · shell"), "plain header title:\n{s}");
        assert!(!s.contains("1:PowerShell") && !s.contains(" + "), "no tab pills:\n{s}");
    }

    #[test]
    fn scroll_repaints_only_transcript_rows() {
        // The anti-flicker property, end to end: after the first frame, a
        // wheel scroll writes the transcript rows and nothing else — no
        // header/footer/prompt repaint, and an idle frame writes nothing.
        let (tx, rx) = channel();
        let tab = ShellTab::spawn(1, 40, 6, &tx).expect("spawn shell tab");
        let (chat_tx, chat_rx) = channel();
        let mut app = App {
            tabs: vec![tab],
            active: 0,
            agent: None,
            agent_focus: false,
            prompt: String::new(),
            prompt_cursor: 0,
            prompt_focus: false,
            prompt_history: Vec::new(),
            history_idx: None,
            history_stash: String::new(),
            completion: None,
            shell_mode: false,
            file_index: Vec::new(),
            agent_label: "opencode".into(),
            status_cwd: "~".into(),
            status_branch: "-".into(),
            home_lines: Vec::new(),
            chat_active: true,
            chat_visible: true,
            chat_lines: (0..80).map(|i| ChatLine::System(format!("history line {i:02}"))).collect(),
            chat_scroll: 0,
            chat_max: std::cell::Cell::new(0),
            chat_cache: std::cell::RefCell::new(ChatRender::default()),
            last_text_id: None,
            last_reasoning_id: None,
            backend_busy: false,
            turn_start: None,
            thought_start: None,
            turn_tokens: 0,
            turn_input: 0,
            turn_output: 0,
            turn_reasoning: 0,
            turn_cache: 0,
            turn_cost: 0.0,
            opencode_session: None,
            chat_tx,
            chat_rx,
            rx,
            next_id: 2,
        };
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let mut cache = FrameCache::new();
        let mut frame: Vec<u8> = Vec::new();
        draw(&app, &mut frame).expect("draw");
        assert!(cache.diff(&frame, cols, rows).is_some(), "first frame paints");
        assert!(app.chat_max.get() > 6, "transcript is scrollable");

        // Idle: nothing to write.
        frame.clear();
        draw(&app, &mut frame).expect("draw idle");
        assert!(cache.diff(&frame, cols, rows).is_none(), "idle frame writes nothing");

        // Scrolled: transcript rows only.
        app.chat_scroll = 6;
        frame.clear();
        draw(&app, &mut frame).expect("draw scrolled");
        let s = String::from_utf8_lossy(&cache.diff(&frame, cols, rows).expect("scroll writes")).into_owned();
        assert!(s.contains("history line "), "transcript repainted:\n{s}");
        assert!(!s.contains("warp · agent"), "header must not be repainted:\n{s}");
        assert!(!s.contains("Agent mode"), "prompt/status strip must not be repainted:\n{s}");
        assert!(!s.contains("Ctrl+D exit"), "footer must not be repainted:\n{s}");
        // The wheel stops at the top of the transcript (no blank space, no
        // pointless repaint).
        app.chat_scroll = app.chat_max.get();
        let up = MouseEvent { kind: MouseEventKind::ScrollUp, column: 5, row: 5, modifiers: KeyModifiers::NONE };
        assert!(!handle_mouse(&mut app, &up));
        assert_eq!(app.chat_scroll, app.chat_max.get());
    }

    #[test]
    fn frame_cache_only_writes_changed_chunks() {
        // Three rows painted in three separate moves.
        let f1 = b"\x1b[1;1Ha\x1b[2;1Hb\x1b[3;1Hc";
        let mut cache = FrameCache::new();
        let first = cache.diff(f1, 10, 5).expect("first frame writes").to_vec();
        let s1 = String::from_utf8_lossy(&first);
        assert!(cache.dirty);
        assert!(s1.starts_with("\u{1b}[?2026h"), "synchronized update start: {s1:?}");
        assert!(s1.ends_with("\u{1b}[?2026l"), "synchronized update end: {s1:?}");
        assert!(s1.contains("\u{1b}[2J"), "first frame clears: {s1:?}");
        for row in ["Ha", "Hb", "Hc"] {
            assert!(s1.contains(row), "first frame paints every row: {s1:?}");
        }

        // Nothing changed: no drawing bytes at all (so no repaint, no
        // flicker) — only the synchronized-update markers.
        assert!(cache.diff(f1, 10, 5).is_none(), "idle frame writes nothing");
        assert!(!cache.dirty);

        // One row changed: exactly that chunk is written.
        let f2 = b"\x1b[1;1Ha\x1b[2;1HZ\x1b[3;1Hc";
        let changed = cache.diff(f2, 10, 5).expect("changed row writes").to_vec();
        let s2 = String::from_utf8_lossy(&changed);
        assert!(cache.dirty);
        assert!(s2.contains("\u{1b}[2;1HZ"), "changed row: {s2:?}");
        assert!(!s2.contains("Ha") && !s2.contains("Hc"), "unchanged rows skipped: {s2:?}");

        // Resize: clear and repaint everything.
        let resized = cache.diff(f2, 20, 5).expect("resize writes").to_vec();
        let s3 = String::from_utf8_lossy(&resized);
        assert!(cache.dirty);
        assert!(s3.contains("\u{1b}[2J"), "resize clears: {s3:?}");
        assert!(s3.contains("Ha") && s3.contains("Hc"), "resize repaints: {s3:?}");
    }

    #[test]
    fn wheel_scrolls_shell_scrollback() {
        let (tx, rx2) = channel();
        let mut tab = ShellTab::spawn(1, 40, 6, &tx).expect("spawn shell tab");
        for i in 0..40 {
            tab.parser.process(format!("line {i}\r\n").as_bytes());
        }
        assert!(tab.parser.screen().scrollback_len() > 0, "history exists");
        let (chat_tx, chat_rx) = channel();
        let mut app = App {
            tabs: vec![tab],
            active: 0,
            agent: None,
            agent_focus: false,
            prompt: String::new(),
            prompt_cursor: 0,
            prompt_focus: true,
            prompt_history: Vec::new(),
            history_idx: None,
            history_stash: String::new(),
            completion: None,
            shell_mode: false,
            file_index: Vec::new(),
            agent_label: "opencode".into(),
            status_cwd: "~".into(),
            status_branch: "-".into(),
            home_lines: Vec::new(),
            chat_active: false,
            chat_visible: true,
            chat_lines: Vec::new(),
            chat_scroll: 0,
            chat_max: std::cell::Cell::new(0),
            chat_cache: std::cell::RefCell::new(ChatRender::default()),
            last_text_id: None,
            last_reasoning_id: None,
            backend_busy: false,
            turn_start: None,
            thought_start: None,
            turn_tokens: 0,
            turn_input: 0,
            turn_output: 0,
            turn_reasoning: 0,
            turn_cache: 0,
            turn_cost: 0.0,
            opencode_session: None,
            chat_tx,
            chat_rx,
            rx: rx2,
            next_id: 2,
        };
        let up = MouseEvent { kind: MouseEventKind::ScrollUp, column: 5, row: 5, modifiers: KeyModifiers::NONE };
        let down = MouseEvent { kind: MouseEventKind::ScrollDown, column: 5, row: 5, modifiers: KeyModifiers::NONE };
        assert!(handle_mouse(&mut app, &up));
        assert_eq!(app.tabs[0].parser.screen().scrollback(), 3);
        assert!(handle_mouse(&mut app, &up));
        assert_eq!(app.tabs[0].parser.screen().scrollback(), 6);
        assert!(handle_mouse(&mut app, &down));
        assert_eq!(app.tabs[0].parser.screen().scrollback(), 3);
        // Back at the live bottom: nothing to redraw.
        for _ in 0..3 {
            handle_mouse(&mut app, &down);
        }
        assert_eq!(app.tabs[0].parser.screen().scrollback(), 0);
        assert!(!handle_mouse(&mut app, &down));
    }
    #[test]
    fn shortcut_detection() {
        assert!(is_ctrl(&key(KeyCode::Char('t'), KeyModifiers::CONTROL), 't'));
        assert!(is_ctrl(&key(KeyCode::Char('T'), KeyModifiers::CONTROL | KeyModifiers::SHIFT), 't'));
        assert!(!is_ctrl(&key(KeyCode::Char('t'), KeyModifiers::NONE), 't'));
        assert!(!is_ctrl(&key(KeyCode::Char('t'), KeyModifiers::CONTROL | KeyModifiers::ALT), 't'));
    }

    #[test]
    fn completion_mention_and_slash() {
        let files = vec![
            "PRODUCT.md".to_owned(),
            "TECH.md".into(),
            "src/term.rs".into(),
            "src/theme.rs".into(),
            "README.md".into(),
        ];
        // @mention: prefix hits first, File kind, insert adds a space.
        let c = compute_completion("look at @PRO", 12, &files).expect("mention");
        assert_eq!(c.kind, CompletionKind::Mention);
        assert_eq!(c.items[0].label, "PRODUCT.md");
        assert_eq!(c.items[0].kind_label, "File");
        assert_eq!(c.items[0].insert, "@PRODUCT.md ");
        assert_eq!(c.start, 8);
        // Dirs complete without trailing space so typing continues into them.
        let c = compute_completion("@src/", 5, &files).expect("dir mention");
        assert!(c.items.iter().all(|i| i.label.starts_with("src/")));
        // Slash commands at line start, `/mode` inserts a trailing space.
        let c = compute_completion("/mo", 3, &files).expect("slash");
        assert_eq!(c.items[0].insert, "/mode ");
        assert_eq!(c.items[0].exec, None);
        let c = compute_completion("/cl", 3, &files).expect("slash clear");
        assert_eq!(c.items[0].exec.as_deref(), Some("/clear"));
        // /mode argument completion.
        let c = compute_completion("/mode sh", 8, &files).expect("mode arg");
        assert_eq!(c.items[0].insert, "shell");
        assert_eq!(c.items[0].exec.as_deref(), Some("/mode shell"));
        // No completion mid-sentence without @ or leading /.
        assert!(compute_completion("hello world", 11, &files).is_none());
        assert!(compute_completion("plain text", 5, &files).is_none());
    }

    #[test]
    fn prompt_cursor_editing_and_window() {
        let mut p = "hello world".to_owned();
        let mut cur = p.chars().count();
        pb_backspace(&mut p, &mut cur);
        assert_eq!((p.as_str(), cur), ("hello worl", 10));
        pb_insert(&mut p, &mut cur, '!');
        assert_eq!(p, "hello worl!");
        cur = 5;
        pb_delete_word_back(&mut p, &mut cur);
        assert_eq!((p.as_str(), cur), (" worl!", 0));
        // Window keeps the cursor visible and shows the tail at the end.
        assert_eq!(prompt_window(10, 0, 4), (0, 4));
        assert_eq!(prompt_window(10, 10, 4), (6, 10));
        let (s, e) = prompt_window(10, 5, 4);
        assert!(s <= 5 && 5 < e, "{s}..{e}");
        assert_eq!(prompt_window(3, 2, 9), (0, 3));
        // Home/end style ops via char_byte_idx round-trip.
        let mut p2 = "abc".to_owned();
        let mut c2 = 0usize;
        pb_delete(&mut p2, &mut c2);
        assert_eq!(p2, "bc");
    }

    #[test]
    fn mode_slash_and_range_parsing() {
        assert!(prompt_is_shell("!ls", false));
        assert!(prompt_is_shell(" ! ls", false));
        assert!(prompt_is_shell("cargo test", true));
        assert!(!prompt_is_shell("/clear", true));
        assert!(!prompt_is_shell("ask the agent", false));
        assert_eq!(parse_slash("/mode shell"), Some(("mode".into(), "shell".into())));
        assert_eq!(parse_slash("/clear"), Some(("clear".into(), String::new())));
        assert_eq!(parse_slash("hello"), None);
        assert_eq!(parse_slash("/"), None);
        let r = prompt_ranges("!vi @x/y");
        assert_eq!(r.shell_from, Some(0));
        let r = prompt_ranges("/mode shell");
        assert_eq!(r.slash, Some((0, 5)));
        let r = prompt_ranges("read @PRODUCT.md please");
        assert_eq!(r.mentions, vec![(5, 16)]);
    }

    #[test]
    fn thought_and_token_formatting() {
        assert_eq!(fmt_thought(1), "Thought for 1 second");
        assert_eq!(fmt_thought(3), "Thought for 3 seconds");
        assert_eq!(fmt_elapsed(35), "35s");
        assert_eq!(fmt_elapsed(65), "1m 05s");
        assert_eq!(fmt_count(340), "340");
        assert_eq!(fmt_count(12400), "12.4k");
        assert_eq!(fmt_count(12000), "12k");
        // The ok-reply case: 10k "tokens" is really 9.9k of input
        // context plus a handful of output — show it that way.
        assert_eq!(usage_suffix(9868, 10, 22, 0, 9900), "9.9k in · 10 out · 22 reasoning");
        assert_eq!(usage_suffix(0, 0, 0, 0, 999), "999 tokens");
        assert_eq!(usage_suffix(0, 0, 0, 0, 0), "");
        assert!(spinner_frame(Duration::from_millis(0)) != '\0');
    }

    #[test]
    fn draw_agent_view_timeline_and_picker() {
        let (tx, rx2) = channel();
        let mut tab = ShellTab::spawn(1, 40, 6, &tx).expect("spawn shell tab");
        tab.parser.process(b"$ ls\r\n");
        let (chat_tx, chat_rx) = channel();
        let mut app = App {
            tabs: vec![tab],
            active: 0,
            agent: None,
            agent_focus: false,
            prompt: "@PRO".into(),
            prompt_cursor: 4,
            prompt_focus: true,
            prompt_history: Vec::new(),
            history_idx: None,
            history_stash: String::new(),
            completion: None,
            shell_mode: false,
            file_index: vec!["PRODUCT.md".into(), "TECH.md".into()],
            agent_label: "opencode".into(),
            status_cwd: "~/warp".into(),
            status_branch: "main".into(),
            home_lines: Vec::new(),
            chat_active: true,
            chat_visible: true,
            chat_lines: vec![
                ChatLine::User("review the draft".into()),
                ChatLine::Thought("Thought for 3 seconds".into()),
                ChatLine::Tool { id: "c1".into(), summary: "Ran `nl -ba PRODUCT.md`".into(), running: false, failed: false, has_detail: true },
                ChatLine::Assistant("The draft has a clear happy path.".into()),
                ChatLine::Meta(":: 35s · 12.4k tokens".into()),
            ],
            chat_scroll: 0,
            chat_max: std::cell::Cell::new(0),
            chat_cache: std::cell::RefCell::new(ChatRender::default()),
            last_text_id: None,
        last_reasoning_id: None,
            backend_busy: false,
            turn_start: None,
            thought_start: None,
            turn_tokens: 0,
            turn_input: 0,
            turn_output: 0,
            turn_reasoning: 0,
            turn_cache: 0,
            turn_cost: 0.0,
            opencode_session: None,
            chat_tx,
            chat_rx,
            rx: rx2,
            next_id: 2,
        };
        app.refresh_completion();
        assert!(app.agent_view());
        let mut out: Vec<u8> = Vec::new();
        draw(&app, &mut out).expect("draw");
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("Thought for 3 seconds"), "thought row:\n{s}");
        assert!(s.contains("Ran `nl -ba PRODUCT.md`"), "tool row:\n{s}");
        assert!(s.contains(":: 35s"), "turn meta:\n{s}");
        assert!(s.contains("Agent mode"), "mode line:\n{s}");
        assert!(s.contains("48;2;184;188;240"), "lavender picker selection:\n{s}");
        assert!(s.contains("PRODUCT.md"), "picker item:\n{s}");
        // While busy, confirmed per-step tokens show live in the
        // thought row and the footer mode line.
        app.backend_busy = true;
        app.turn_tokens = 3412;
        app.turn_input = 3400;
        app.turn_output = 12;
        app.thought_start = Some(Instant::now());
        app.turn_start = Some(Instant::now());
        let mut out2: Vec<u8> = Vec::new();
        draw(&app, &mut out2).expect("draw busy");
        let s2 = String::from_utf8_lossy(&out2);
        assert!(s2.contains("Thought for 0s"), "live thought row:\n{s2}");
        assert!(s2.contains("3.4k in"), "live token breakdown:\n{s2}");
        assert!(s2.contains("12 out"), "live token breakdown:\n{s2}");

        // The rendered transcript is cached: re-drawing unchanged text
        // reuses it (scroll frames re-show the same lines), and only new
        // text forces a rebuild.
        app.backend_busy = false;
        let key = app.chat_cache.borrow().key;
        let rendered = app.chat_cache.borrow().visual.len();
        assert!(key != 0 && rendered > 0, "cache populated by draw");
        let mut out3: Vec<u8> = Vec::new();
        draw(&app, &mut out3).expect("draw again");
        assert_eq!(app.chat_cache.borrow().key, key, "unchanged text reuses the cache");
        assert_eq!(app.chat_cache.borrow().visual.len(), rendered);
        app.chat_lines.push(ChatLine::Assistant("### Later".into()));
        let mut out4: Vec<u8> = Vec::new();
        draw(&app, &mut out4).expect("draw changed");
        assert_ne!(app.chat_cache.borrow().key, key, "new text re-renders");
        assert!(String::from_utf8_lossy(&out4).contains("Later"));
    }}
