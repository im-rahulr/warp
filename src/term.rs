//! Nano terminal environment (`warp term`): a fullscreen text UI over real
//! shell PTYs, in the spirit of Warp's terminal (and its TUI mode).
//!
//! Selected behaviors:
//! - Full-screen alternate-screen TUI with a VT grid rendered from each
//!   shell's PTY output (ANSI colors/attributes preserved per cell run).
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

use std::io::{Read as _, Write};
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
use vt100::{Color as VtColor, Parser};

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

fn content_rows(rows: u16) -> u16 {
    rows.saturating_sub(header_height() + footer_height()).max(1)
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
    rx: Receiver<(u64, Bytes)>,
    next_id: u64,
}

impl App {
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
        let (left_w, _) = content_layout(cols, self.agent.is_some() || self.agent_focus);
        let cols = if self.agent.is_some() { left_w } else { cols };
        let rows = content_rows(rows);
        let id = self.next_id;
        self.next_id += 1;
        let mut tab = ShellTab::spawn(id, cols.max(1), rows, tx)?;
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
        let mut tab = ShellTab::spawn(id, right_w.max(1), content_rows(rows), tx)?;
        tab.title = "agent".to_owned();
        self.agent = Some(tab);
        Ok(())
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
        let (left_w, right_w) = content_layout(cols, self.agent.is_some());
        for tab in &mut self.tabs {
            tab.resize(left_w.max(1), crows);
        }
        if let Some(agent) = &mut self.agent {
            agent.resize(right_w.max(1), crows);
        }
    }
}

// -------------------------------------------------------------------- entry

/// Runs the fullscreen nano terminal. Returns the process exit code.
pub fn run() -> u8 {
    let (tx, rx): OutputChannel = channel();
    let mut app = App {
        tabs: Vec::new(),
        active: 0,
        agent: None,
        agent_focus: false,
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
        if let Err(e) = app.spawn_tab(tx, None) {
            let _ = tx.send((u64::MAX, format!("\r\n[warp-nano] {e}\r\n").into_bytes()));
        } else {
            app.active = app.tabs.len() - 1;
        }
        return false;
    }
    if is_ctrl(key, 'w') {
        return app.close_focused();
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        if let KeyCode::Char(c) = key.code {
            if ('1'..='9').contains(&c) {
                let idx = (c as usize) - ('1' as usize);
                if idx < app.tabs.len() {
                    app.active = idx;
                    app.agent_focus = false;
                }
                return false;
            }
        }
    }
    if key.code == KeyCode::F(2) {
        if app.agent.is_none() {
            match app.spawn_agent(tx) {
                Ok(()) => app.agent_focus = true,
                Err(_) => {}
            }
        } else {
            app.agent_focus = !app.agent_focus;
        }
        // Layout changed: refit PTY/parser sizes.
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        app.resize_all(cols, rows);
        return false;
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

fn map_color(c: VtColor) -> CtColor {
    match c {
        VtColor::Default => CtColor::Reset,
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
        SetForegroundColor(map_color(fg)),
        SetBackgroundColor(map_color(bg))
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
) -> Result<(), String> {
    let screen = tab.parser.screen();
    for row in 0..height {
        queue!(out, cursor::MoveTo(x0, y0 + row)).map_err(|e| e.to_string())?;
        let mut style: Option<StyleKey> = None;
        let mut text = String::new();
        for col in 0..width {
            let cell = screen.cell(row, col);
            let (contents, key) = match cell {
                Some(c) => {
                    let key = (
                        c.fgcolor(),
                        c.bgcolor(),
                        c.bold(),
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
    Ok(())
}

fn draw(app: &App, out: &mut impl Write) -> Result<(), String> {
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    let crows = content_rows(rows);
    let (left_w, right_w) = content_layout(cols, app.agent.is_some());

    queue!(out, cursor::Hide, terminal::Clear(terminal::ClearType::All))
        .map_err(|e| e.to_string())?;

    // Header with tab titles.
    let mut header = String::from(" warp-nano ");
    for (i, tab) in app.tabs.iter().enumerate() {
        let marker = if i == app.active && !app.agent_focus { "*" } else { "" };
        header.push_str(&format!("[{}:{}]{} ", i + 1, tab.title, marker));
    }
    if app.agent.is_some() {
        header.push_str(&format!("[agent]{} ", if app.agent_focus { "*" } else { "" }));
    }
    let header: String = header.chars().take(cols as usize).collect();
    queue!(
        out,
        cursor::MoveTo(0, 0),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetAttribute(Attribute::Bold),
        SetBackgroundColor(CtColor::AnsiValue(238)),
        Print(header),
        SetAttribute(Attribute::Reset),
        ResetColor
    )
    .map_err(|e| e.to_string())?;

    // Main pane.
    if let Some(tab) = app.tabs.get(app.active) {
        draw_pane(out, tab, 0, header_height(), left_w, crows)?;
    }

    // Agent pane with separator.
    if let Some(agent) = &app.agent {
        let sep_x = left_w;
        for row in 0..crows {
            queue!(out, cursor::MoveTo(sep_x, header_height() + row), Print("│"))
                .map_err(|e| e.to_string())?;
        }
        draw_pane(out, agent, left_w + 1, header_height(), right_w, crows)?;
    }

    // Footer with focused pane + hints.
    let focused_name = if app.agent_focus {
        "agent pane (run `opencode`, `claude`, `codex`, … here)".to_owned()
    } else {
        app.tabs
            .get(app.active)
            .map(|t| format!("tab {}: {}", app.active + 1, t.title))
            .unwrap_or_default()
    };
    let footer = format!(
        " {focused_name} · Ctrl+T new tab · Ctrl+W close · Alt+1-9 switch · F2 agent pane "
    );
    let footer: String = footer.chars().take(cols as usize).collect();
    queue!(
        out,
        cursor::MoveTo(0, rows.saturating_sub(1)),
        ResetColor,
        SetAttribute(Attribute::Reset),
        SetAttribute(Attribute::Dim),
        Print(footer),
        SetAttribute(Attribute::Reset)
    )
    .map_err(|e| e.to_string())?;

    // Cursor from the focused pane's VT state.
    if let Some(tab) = app.focused() {
        let screen = tab.parser.screen();
        if !screen.hide_cursor() {
            let (crow, ccol) = screen.cursor_position();
            let (x_off, w) = if app.agent_focus && app.agent.is_some() {
                (left_w + 1, right_w)
            } else {
                (0, left_w)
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
        assert_eq!(content_rows(24), 22);
        assert_eq!(content_rows(1), 1);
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
