use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use serde_json::Value;
use std::{
    collections::{BTreeSet, VecDeque},
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}
fn dimensions() -> io::Result<(u16, u16, u16)> {
    let (w, h) = terminal::size()?;
    let side = if w >= 84 { 29 } else { 0 };
    Ok((
        w.saturating_sub(side).max(1),
        h.saturating_sub(1).max(1),
        side,
    ))
}
fn key_bytes(key: KeyEvent, app_cursor: bool) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut bytes = if ctrl {
        match key.code {
            KeyCode::Char(c) if c.is_ascii_alphabetic() => {
                vec![(c.to_ascii_lowercase() as u8) - b'a' + 1]
            }
            _ => vec![],
        }
    } else {
        match key.code {
            KeyCode::Char(c) => c.to_string().into_bytes(),
            KeyCode::Enter => vec![b'\r'],
            KeyCode::Backspace => vec![127],
            KeyCode::Tab => vec![b'\t'],
            KeyCode::BackTab => b"\x1b[Z".to_vec(),
            KeyCode::Esc => vec![27],
            KeyCode::F(2) => b"\x1bOQ".to_vec(),
            KeyCode::F(3) => b"\x1bOR".to_vec(),
            KeyCode::F(5) => b"\x1b[15~".to_vec(),
            KeyCode::Up => if app_cursor { b"\x1bOA" } else { b"\x1b[A" }.to_vec(),
            KeyCode::Down => if app_cursor { b"\x1bOB" } else { b"\x1b[B" }.to_vec(),
            KeyCode::Right => if app_cursor { b"\x1bOC" } else { b"\x1b[C" }.to_vec(),
            KeyCode::Left => if app_cursor { b"\x1bOD" } else { b"\x1b[D" }.to_vec(),
            KeyCode::Home => b"\x1b[H".to_vec(),
            KeyCode::End => b"\x1b[F".to_vec(),
            KeyCode::Delete => b"\x1b[3~".to_vec(),
            KeyCode::PageUp => b"\x1b[5~".to_vec(),
            KeyCode::PageDown => b"\x1b[6~".to_vec(),
            _ => vec![],
        }
    };
    if alt {
        bytes.insert(0, 27);
    }
    bytes
}
fn clipped(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = UnicodeWidthStr::width(c.to_string().as_str());
        if used + w > width {
            break;
        }
        if !c.is_control() {
            out.push(c);
            used += w;
        }
    }
    out
}
fn clipped_tail(s: &str, width: usize) -> String {
    if UnicodeWidthStr::width(s) <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut chars = Vec::new();
    let mut used = 0;
    for ch in s.chars().rev() {
        let cell_width = UnicodeWidthStr::width(ch.to_string().as_str());
        if used + cell_width > width.saturating_sub(1) {
            break;
        }
        if !ch.is_control() {
            chars.push(ch);
            used += cell_width;
        }
    }
    chars.reverse();
    format!("…{}", chars.into_iter().collect::<String>())
}

fn at_prompt_start(screen: &vt100::Screen, width: u16) -> bool {
    let (row, col) = screen.cursor_position();
    col == UnicodeWidthStr::width(crate::input::prompt_prefix()) as u16
        && screen.rows(0, width).nth(row as usize)
            .is_some_and(|line| line.starts_with(crate::input::prompt_prefix()))
}

struct SessionHistory {
    sessions: Vec<crate::ManagedSessionSummary>,
    selected: usize,
    error: Option<String>,
}

fn draw_session_history(history: &SessionHistory, width: u16, height: u16, theme: &str) -> io::Result<()> {
    let mut out = io::stdout();
    let accent = match theme {
        "chrome" => 250, "clawie-red" => 203, "ocean" => 75,
        "mint" => 114, "lavender" => 141, _ => 208,
    };
    execute!(out, Hide, Clear(ClearType::All), MoveTo(0, 0))?;
    write!(out, "\x1b[1;38;5;{accent}m{}\x1b[0m", clipped("  Session history", width as usize))?;
    if height > 1 {
        execute!(out, MoveTo(0, 1))?;
        write!(out, "\x1b[2m{}\x1b[0m", clipped("  ↑/↓ browse · Enter open · Esc or → return", width as usize))?;
    }
    let available = height.saturating_sub(3) as usize;
    let start = history.selected.saturating_add(1).saturating_sub(available);
    if let Some(error) = &history.error {
        if height > 3 { execute!(out, MoveTo(0, 3))?; write!(out, "{}", clipped(error, width as usize))?; }
    } else if history.sessions.is_empty() {
        if height > 3 { execute!(out, MoveTo(0, 3))?; write!(out, "  No saved sessions yet.")?; }
    } else {
        for (offset, session) in history.sessions.iter().skip(start).take(available).enumerate() {
            execute!(out, MoveTo(0, 3 + offset as u16))?;
            let selected = start + offset == history.selected;
            let line = format!("  {}  {}  ·  {} messages  ·  {}", if selected { "›" } else { " " }, session.title.as_deref().unwrap_or("New session"), session.message_count, session.id);
            if selected { write!(out, "\x1b[1;38;5;{accent}m")?; }
            write!(out, "{}\x1b[0m", clipped(&line, width as usize))?;
        }
    }
    out.flush()
}

/// Move within a visible single-line prompt. Complex grapheme clusters are
/// left to keyboard editing rather than guessing at terminal cell boundaries.
fn input_click_steps(screen: &vt100::Screen, width: u16, column: u16, row: u16) -> Option<Vec<u8>> {
    if screen.scrollback() != 0 || screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None {
        return None;
    }
    let (cursor_row, cursor_col) = screen.cursor_position();
    if row != cursor_row || cursor_col >= width {
        return None;
    }
    let line = screen.rows(0, width).nth(row as usize)?;
    if !line.starts_with(crate::input::prompt_prefix()) {
        return None;
    }
    let start = UnicodeWidthStr::width(crate::input::prompt_prefix()) as u16;
    if cursor_col < start {
        return None;
    }
    let mut end = start;
    for col in start..width {
        let cell = screen.cell(row, col)?;
        if cell.has_contents() {
            end = col + if cell.is_wide() { 2 } else { 1 };
        }
    }
    let mut boundaries = vec![start];
    let mut col = start;
    while col < end {
        let cell = screen.cell(row, col)?;
        if cell.is_wide_continuation() {
            return None;
        }
        let mut chars = cell.contents().chars();
        if let Some(ch) = chars.next() {
            let cp = ch as u32;
            if chars.next().is_some()
                || (0x1f1e6..=0x1f1ff).contains(&cp)
                || (0x1f3fb..=0x1f3ff).contains(&cp)
                || cp == 0x200d
            {
                return None;
            }
        }
        col = col.saturating_add(if cell.is_wide() { 2 } else { 1 });
        boundaries.push(col);
    }
    let current = boundaries
        .iter()
        .position(|&boundary| boundary == cursor_col)?;
    let target_column = column.clamp(start, end);
    let target = boundaries
        .iter()
        .rposition(|&boundary| boundary <= target_column)
        .unwrap_or(0);
    let (arrow, count): (&[u8], usize) = if target < current {
        (b"\x1b[D", current - target)
    } else {
        (b"\x1b[C", target - current)
    };
    Some(arrow.repeat(count))
}

fn clicked_file_path(screen: &vt100::Screen, width: u16, column: u16, row: u16, workspace: &Path) -> Option<PathBuf> {
    if column >= width || screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None {
        return None;
    }
    let line = screen.rows(0, width).nth(row as usize)?;
    if row == screen.cursor_position().0 && line.starts_with(crate::input::prompt_prefix()) {
        return None;
    }
    let cells = (0..width).map(|col| screen.cell(row, col).map(|cell| cell.contents()).unwrap_or_default()).collect::<Vec<_>>();
    let is_boundary = |cell: &str| cell.is_empty() || cell.chars().all(char::is_whitespace);
    if is_boundary(&cells[column as usize]) { return None; }
    let mut start = column as usize;
    let mut end = start + 1;
    while start > 0 && !is_boundary(&cells[start - 1]) { start -= 1; }
    while end < cells.len() && !is_boundary(&cells[end]) { end += 1; }
    let quoted = ["`", "\""].into_iter().find_map(|quote| {
        let left = (0..=column as usize).rev().find(|&i| cells[i] == quote)?;
        let right = (column as usize + 1..cells.len()).find(|&i| cells[i] == quote)?;
        Some(cells[left + 1..right].concat())
    });
    let token = quoted.unwrap_or_else(|| cells[start..end].concat());
    let token = token.trim_matches(|c: char| matches!(c, '`' | '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':'));
    if token.contains("://") || !(token.starts_with('/') || token.starts_with("./") || token.starts_with("../") || token.contains('/') || Path::new(token).extension().is_some()) {
        return None;
    }
    let path = Path::new(token);
    let path = if path.is_absolute() { path.to_path_buf() } else { workspace.join(path) };
    path.canonicalize().ok()
}

fn reveal_path(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        if path.is_file() { command.arg("-R"); }
        command.arg(path);
        command
    };
    #[cfg(not(target_os = "macos"))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(if path.is_file() { path.parent().unwrap_or(path) } else { path });
        command
    };
    command.spawn().map(|_| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TabSlot {
    index: usize,
    start: u16,
    width: u16,
}

fn header_layout(count: usize, active: usize, columns: u16) -> (Vec<TabSlot>, Option<(u16, u16)>) {
    if count == 0 || columns < 8 {
        return (Vec::new(), None);
    }
    // Keep a generous five-cell hit target around the compact + button.
    let reserve = if count < 6 && columns >= 13 { 5 } else { 0 };
    let available = columns - reserve;
    let slot_width = (available / count as u16).clamp(8, 22);
    let visible = (available / slot_width).max(1) as usize;
    let first = active
        .saturating_add(1)
        .saturating_sub(visible)
        .min(count.saturating_sub(visible));
    let slots: Vec<_> = (first..count)
        .take(visible)
        .enumerate()
        .map(|(position, index)| TabSlot {
            index,
            start: (position as u16) * slot_width,
            width: slot_width,
        })
        .collect();
    let end = slots.last().map_or(0, |slot| slot.start + slot.width);
    let new_button = (reserve > 0).then_some((end, end.saturating_add(reserve).min(columns)));
    (slots, new_button)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactAction {
    Task,
    Theme,
    Model,
    Menu,
}
fn compact_actions(
    slots: &[TabSlot],
    new_button: Option<(u16, u16)>,
    columns: u16,
) -> Vec<(u16, u16, CompactAction, &'static str)> {
    let mut x = new_button.map_or_else(
        || slots.last().map_or(0, |slot| slot.start + slot.width),
        |(_, end)| end,
    );
    let mut actions = Vec::new();
    for (action, label) in [
        (CompactAction::Task, " [Task]"),
        (CompactAction::Theme, " [Theme]"),
        (CompactAction::Model, " [Model]"),
        (CompactAction::Menu, " [Menu]"),
    ] {
        let end = x.saturating_add(label.len() as u16);
        if end > columns {
            break;
        }
        actions.push((x, end, action, label));
        x = end;
    }
    actions
}

fn tab_title(tab: &Tab, width: usize) -> String {
    let fallback = format!("Clawie {}", tab.id);
    let title = tab.status["title"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&fallback);
    if UnicodeWidthStr::width(title) <= width {
        title.to_string()
    } else if width > 1 {
        format!("{}…", clipped(title, width - 1))
    } else {
        clipped(title, width)
    }
}

fn connected_mcp_sidebar_lines(status: &Value) -> Vec<String> {
    let names = status["servers"].as_array().into_iter().flatten()
        .filter_map(Value::as_str)
        .filter(|name| !status["pending"].as_array().is_some_and(|pending|
            pending.iter().any(|item| item.as_str() == Some(*name))))
        .collect::<Vec<_>>();
    if names.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["── MCP servers ──────────".to_string()];
    lines.extend(names.into_iter().map(|name| format!("  ● {name}")));
    lines
}

fn draw(
    screen: &vt100::Screen,
    width: u16,
    height: u16,
    side: u16,
    status: &Value,
    started: Instant,
    tabs: &[Tab],
    active: usize,
) -> io::Result<()> {
    let mut out = io::stdout();
    execute!(out, Hide, MoveTo(0, 0), Clear(ClearType::CurrentLine))?;
    let (slots, new_button) = header_layout(tabs.len(), active, width + side);
    let chrome = status["theme"].as_str() == Some("chrome");
    let (accent, active_background) = match status["theme"].as_str() {
        Some("chrome") => (250, 240),
        Some("clawie-red") => (203, 88),
        Some("ocean") => (75, 24),
        Some("mint") => (114, 22),
        Some("lavender") => (141, 60),
        _ => (208, 94),
    };
    for slot in &slots {
        let tab = &tabs[slot.index];
        let title = tab_title(tab, slot.width.saturating_sub(5) as usize);
        let padding = slot.width as usize - 5 - UnicodeWidthStr::width(title.as_str());
        let marker = if tab.status["idle"].as_bool() == Some(false) {
            "●"
        } else {
            "·"
        };
        if slot.index == active {
            write!(out, "\x1b[48;5;{active_background};38;5;255m")?;
        } else if chrome {
            write!(out, "\x1b[38;5;250m")?;
        } else {
            write!(out, "\x1b[2m")?;
        }
        write!(out, " {} {}{}× \x1b[0m", marker, title, " ".repeat(padding))?;
    }
    if new_button.is_some() {
        write!(
            out,
            "\x1b[38;5;{}m  +  \x1b[0m",
            match status["theme"].as_str() {
                Some("chrome") => 255,
                Some("clawie-red") => 196,
                Some("ocean") => 75,
                Some("mint") => 114,
                Some("lavender") => 141,
                _ => 208,
            }
        )?;
    }
    if side == 0 {
        for (_, _, _, label) in compact_actions(&slots, new_button, width) {
            write!(
                out,
                "\x1b[38;5;{}m{label}\x1b[0m",
                250
            )?;
        }
    }
    for (row, line) in screen.rows_formatted(0, width).enumerate() {
        execute!(
            out,
            MoveTo(0, row as u16 + 1),
            Clear(ClearType::CurrentLine)
        )?;
        out.write_all(&line)?;
    }
    if side > 0 {
        let elapsed = started.elapsed().as_secs();
        let folder = status["folder"].as_str().unwrap_or("Starting…");
        let model = status["model"].as_str().unwrap_or("Starting…");
        let cost = status["cost"]
            .as_f64()
            .map_or_else(|| "Unavailable".to_string(), |v| format!("~${v:.4}"));
        let token_count = status["tokens"]
            .as_u64()
            .map_or_else(|| "—".to_string(), |v| v.to_string());
        let turns = status["turns"]
            .as_u64()
            .map_or_else(|| "—".to_string(), |v| v.to_string());
        let mut lines = vec![
            String::new(),
            "[ ≡  Commands ]".into(),
            format!(
                "[ ◇  Theme: {} ]",
                status["theme"].as_str().unwrap_or("clawie1")
            ),
            "[ +  New task ]".into(),
            if tabs[active].queue_error.is_some() {
                "! Queue error · retrying".into()
            } else if !tabs[active].queued.is_empty() {
                format!("  {} queued", tabs[active].queued.len())
            } else {
                match status["idle"].as_bool() {
                    Some(false) => "  ● Working · Alt+T".into(),
                    Some(true) => "  · Ready · Alt+T".into(),
                    None => "  · Opening session".into(),
                }
            },
            "── Session ──────────────".into(),
            format!("  Estimate   {cost}"),
            format!("  Tokens     {token_count}"),
            format!("  Turns      {turns}"),
            format!(
                "  Time       {:02}:{:02}:{:02}",
                elapsed / 3600,
                elapsed / 60 % 60,
                elapsed % 60
            ),
            "[ ↗ Open workspace ]".into(),
            format!(
                "  {}",
                clipped_tail(folder, side.saturating_sub(5) as usize)
            ),
            "  Model".into(),
            format!("  [ {} ]", clipped(model, side.saturating_sub(9) as usize)),
            "  Click a file path to reveal".into(),
            "  ← at prompt: history".into(),
        ];
        lines.extend(connected_mcp_sidebar_lines(status));
        for y in 0..height {
            execute!(out, MoveTo(width, y + 1))?;
            write!(out, "\x1b[0;38;5;{accent}m│\x1b[0m")?;
            if let Some(line) = lines.get(y as usize) {
                write!(
                    out,
                    " \x1b[38;5;{}m{}\x1b[0m",
                    250,
                    clipped(line, side.saturating_sub(3) as usize)
                )?;
            }
        }
    }
    let (y, x) = screen.cursor_position();
    execute!(out, MoveTo(x.min(width - 1), y.min(height - 1) + 1))?;
    if !screen.hide_cursor() {
        execute!(out, Show)?;
    }
    out.flush()
}
struct NewTask {
    origin_id: u32,
    prompt: String,
    choosing: bool,
    error: Option<String>,
}
fn task_geometry(columns: u16, rows: u16) -> (u16, u16, u16) {
    let width = columns.saturating_sub(4).min(72).max(1);
    (
        columns.saturating_sub(width) / 2,
        rows.saturating_sub(9) / 2,
        width,
    )
}
fn draw_new_task(task: &NewTask, columns: u16, rows: u16) -> io::Result<()> {
    let mut out = io::stdout();
    let (x, y, w) = task_geometry(columns, rows);
    let inner = w.saturating_sub(2) as usize;
    let title = if task.choosing {
        "─ Where should this run? "
    } else {
        "─ New task "
    };
    let title = clipped(title, inner.saturating_sub(3));
    let padding = inner.saturating_sub(UnicodeWidthStr::width(title.as_str()) + 3);
    let header = format!("╭{title}{}[×]╮", "─".repeat(padding));
    let visible_prompt = clipped_tail(&task.prompt, inner.saturating_sub(4));
    let mut lines = if task.choosing {
        vec![
            " 1  Queue in this session after the current work".to_string(),
            " 2  Open a separate coding session".into(),
            "    New worktree starts from committed HEAD.".into(),
            "    Uncommitted changes are excluded; no automatic merge.".into(),
            "    Click a choice or press 1 / 2 · Esc goes back".into(),
            task.error.clone().unwrap_or_default(),
        ]
    } else {
        vec![
            " Add a prompt while the current work continues.".to_string(),
            format!(" › {visible_prompt}"),
            " Enter to continue · Esc cancels".into(),
            task.error.clone().unwrap_or_default(),
        ]
    };
    lines.insert(0, header);
    lines.push(format!("╰{}╯", "─".repeat(inner)));
    for (row, line) in lines.iter().enumerate() {
        if y + row as u16 >= rows {
            break;
        }
        execute!(out, MoveTo(x, y + row as u16))?;
        let text = if row == 0 || row + 1 == lines.len() || w < 2 {
            clipped(line, w as usize)
        } else {
            let content = clipped(line, inner);
            let padding = inner.saturating_sub(UnicodeWidthStr::width(content.as_str()));
            format!("│{content}{}│", " ".repeat(padding))
        };
        let padding = (w as usize).saturating_sub(UnicodeWidthStr::width(text.as_str()));
        write!(
            out,
            "\x1b[48;5;236;38;5;255m{text}{}\x1b[0m",
            " ".repeat(padding)
        )?;
    }
    if !task.choosing {
        execute!(
            out,
            MoveTo(
                (x + 4 + UnicodeWidthStr::width(visible_prompt.as_str()) as u16)
                    .min(columns.saturating_sub(1)),
                (y + 2).min(rows.saturating_sub(1))
            ),
            Show
        )?;
    }
    out.flush()
}
fn parallel_worktree(cwd: &Path) -> io::Result<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("Separate sessions require a Git project."));
    }
    let root = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let parent = root
        .parent()
        .ok_or_else(|| io::Error::other("Cannot choose a worktree location."))?;
    let name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let branch = format!("clawie/parallel/{nonce}");
    let base = parent.join(format!(".{name}-clawie-parallel"));
    fs::create_dir_all(&base)?;
    let worktree = base.join(nonce.to_string());
    let result = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["worktree", "add", "-b"])
        .arg(&branch)
        .arg(&worktree)
        .arg("HEAD")
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "Could not create worktree: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(worktree)
}

struct Tab {
    id: u32,
    master: Box<dyn portable_pty::MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    rx: mpsc::Receiver<Vec<u8>>,
    parser: vt100::Parser,
    pending: Vec<u8>,
    status: Value,
    status_path: PathBuf,
    queue_path: PathBuf,
    queued: VecDeque<String>,
    inflight: bool,
    queue_error: Option<String>,
    last_signal: Instant,
    started: Instant,
}
impl Tab {
    fn new(
        id: u32,
        width: u16,
        height: u16,
        cwd: Option<&Path>,
        approved: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let pty = NativePtySystem::default().openpty(PtySize {
            rows: height,
            cols: width,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let status_path =
            env::temp_dir().join(format!("clawie-tui-{}-{id}.json", std::process::id()));
        let queue_path =
            env::temp_dir().join(format!("clawie-tui-{}-{id}.queue", std::process::id()));
        let switch_path = queue_path.with_extension("switch");
        // A previous crash may have left files behind when a PID is reused.
        // Never treat stale status as approval for this new session.
        for path in [
            &status_path,
            &status_path.with_extension("tmp"),
            &queue_path,
            &queue_path.with_extension("pending"),
            &switch_path,
        ] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut cmd = CommandBuilder::new(env::current_exe()?);
        let workspace = match cwd {
            Some(path) => path.to_path_buf(),
            None => env::current_dir()?,
        };
        cmd.cwd(&workspace);
        cmd.env_remove("CLAWIE_TUI_APPROVED_FOLDER");
        if approved {
            cmd.env("CLAWIE_TUI_APPROVED_FOLDER", &workspace);
        }
        cmd.env("CLAWIE_TUI_QUEUE", &queue_path);
        cmd.env("CLAWIE_TUI_SWITCH", &switch_path);
        cmd.args(env::args_os().skip(1));
        cmd.env("CLAWIE_TUI_CHILD", "1");
        cmd.env("CLAWIE_TUI_STATUS", &status_path);
        cmd.env("TERM", "xterm-256color");
        let child = pty.slave.spawn_command(cmd)?;
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader()?;
        let writer = pty.master.take_writer()?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Self {
            id,
            master: pty.master,
            child,
            writer,
            rx,
            parser: vt100::Parser::new(height, width, 1000),
            pending: Vec::new(),
            status: Value::Null,
            status_path,
            queue_path,
            queued: VecDeque::new(),
            inflight: false,
            queue_error: None,
            last_signal: Instant::now() - Duration::from_secs(1),
            started: Instant::now(),
        })
    }
    fn poll(&mut self) -> io::Result<bool> {
        let mut changed = false;
        while let Ok(bytes) = self.rx.try_recv() {
            changed = true;
            self.pending.extend_from_slice(&bytes);
            let mut rest = self.pending.as_slice();
            while let Some(i) = rest.windows(4).position(|w| w == b"\x1b[6n") {
                self.parser.process(&rest[..i]);
                let (r, c) = self.parser.screen().cursor_position();
                write!(self.writer, "\x1b[{};{}R", r + 1, c + 1)?;
                self.writer.flush()?;
                rest = &rest[i + 4..];
            }
            let hold = (1..=3)
                .rev()
                .find(|&n| rest.len() >= n && b"\x1b[6n".starts_with(&rest[rest.len() - n..]))
                .unwrap_or(0);
            self.parser.process(&rest[..rest.len() - hold]);
            self.pending = rest[rest.len() - hold..].to_vec();
        }
        Ok(changed)
    }
    fn update_status(&mut self) -> bool {
        if let Ok(data) = fs::read(&self.status_path) {
            if let Ok(parsed) = serde_json::from_slice(&data) {
                if self.status != parsed {
                    self.status = parsed;
                    return true;
                }
            }
        }
        false
    }
    fn deliver_queued(&mut self) -> io::Result<()> {
        if self.inflight && !self.queue_path.exists() {
            self.queued.pop_front();
            self.inflight = false;
        }
        if self.status["idle"].as_bool() != Some(true) {
            return Ok(());
        }
        if !self.inflight {
            if let Some(prompt) = self.queued.front() {
                let temp = self.queue_path.with_extension("pending");
                {
                    let mut options = fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    let mut file = options.open(&temp)?;
                    if let Err(error) = file.write_all(prompt.as_bytes()) {
                        drop(file);
                        let _ = fs::remove_file(&temp);
                        return Err(error);
                    }
                }
                if let Err(error) = fs::rename(&temp, &self.queue_path) {
                    let _ = fs::remove_file(&temp);
                    return Err(error);
                }
                self.inflight = true;
            }
        }
        if self.inflight && self.last_signal.elapsed() >= Duration::from_secs(1) {
            self.writer.write_all(b"\x1bOS")?;
            self.writer.flush()?;
            self.last_signal = Instant::now();
        }
        Ok(())
    }
    fn resize(&mut self, width: u16, height: u16) -> io::Result<()> {
        self.master
            .resize(PtySize {
                rows: height,
                cols: width,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io::Error::other)?;
        self.parser.screen_mut().set_size(height, width);
        Ok(())
    }
}
impl Drop for Tab {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = fs::remove_file(&self.status_path);
        let _ = fs::remove_file(&self.queue_path);
        let _ = fs::remove_file(self.queue_path.with_extension("pending"));
        let _ = fs::remove_file(self.queue_path.with_extension("switch"));
    }
}

fn collect_approved_folders(tabs: &[Tab], approved: &mut BTreeSet<PathBuf>) {
    for tab in tabs {
        if tab.status["workspace_approved"].as_bool() == Some(true) {
            if let Some(folder) = tab.status["folder"].as_str() {
                if let Ok(canonical) = Path::new(folder).canonicalize() {
                    approved.insert(canonical);
                }
            }
        }
    }
}
fn open_tab(
    id: u32,
    width: u16,
    height: u16,
    folder: &Path,
    approved: &BTreeSet<PathBuf>,
) -> Result<Tab, Box<dyn std::error::Error>> {
    let folder = folder.canonicalize()?;
    Tab::new(id, width, height, Some(&folder), approved.contains(&folder))
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let (mut width, mut height, mut side) = dimensions()?;
    let mut tabs = vec![Tab::new(1, width, height, None, false)?];
    let mut next_id = 2;
    let mut active = 0;
    terminal::enable_raw_mode()?;
    let _guard = TerminalGuard;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        Clear(ClearType::All)
    )?;
    let mut last_status = Instant::now() - Duration::from_secs(1);
    let mut drawn_second = u64::MAX;
    let mut dirty = true;
    let mut new_task: Option<NewTask> = None;
    let mut history: Option<SessionHistory> = None;
    let mut approved_folders = BTreeSet::new();
    loop {
        for tab in &mut tabs {
            if tab.poll()? {
                dirty = true;
            }
        }
        if last_status.elapsed() >= Duration::from_millis(500) {
            for tab in &mut tabs {
                if tab.update_status() {
                    dirty = true;
                }
            }
            last_status = Instant::now();
        }
        collect_approved_folders(&tabs, &mut approved_folders);
        for tab in &mut tabs {
            if tab.queue_error.is_some() && tab.last_signal.elapsed() < Duration::from_secs(1) {
                continue;
            }
            match tab.deliver_queued() {
                Ok(()) => {
                    if tab.queue_error.take().is_some() {
                        dirty = true;
                    }
                }
                Err(error) => {
                    tab.queue_error = Some(error.to_string());
                    tab.last_signal = Instant::now();
                    dirty = true;
                }
            }
        }
        let mut index = 0;
        while index < tabs.len() {
            if tabs[index].child.try_wait()?.is_some() {
                tabs.remove(index);
                if index < active {
                    active -= 1;
                } else if active >= tabs.len() {
                    active = tabs.len().saturating_sub(1);
                }
                dirty = true;
            } else {
                index += 1;
            }
        }
        if tabs.is_empty() {
            break;
        }
        if dirty || drawn_second != tabs[active].started.elapsed().as_secs() {
            let tab = &tabs[active];
            draw(
                tab.parser.screen(),
                width,
                height,
                side,
                &tab.status,
                tab.started,
                &tabs,
                active,
            )?;
            if let Some(task) = &new_task {
                draw_new_task(task, width + side, height + 1)?;
            }
            if let Some(history) = &history {
                draw_session_history(history, width + side, height + 1, tab.status["theme"].as_str().unwrap_or("clawie1"))?;
            }
            drawn_second = tabs[active].started.elapsed().as_secs();
            dirty = false;
        }
        if !event::poll(Duration::from_millis(40))? {
            continue;
        }
        let event = match event::read()? {
            Event::Mouse(mouse)
                if new_task.is_some()
                    && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) =>
            {
                let (x, y, w) = task_geometry(width + side, height + 1);
                if w >= 7 && mouse.row == y && mouse.column >= x + w - 4 && mouse.column < x + w - 1
                {
                    Event::Key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE))
                } else if new_task.as_ref().is_some_and(|task| task.choosing)
                    && mouse.column >= x
                    && mouse.column < x + w
                    && (mouse.row == y + 1 || mouse.row == y + 2)
                {
                    Event::Key(KeyEvent::new(
                        KeyCode::Char(if mouse.row == y + 1 { '1' } else { '2' }),
                        KeyModifiers::NONE,
                    ))
                } else {
                    Event::Mouse(mouse)
                }
            }
            other => other,
        };
        match event {
            Event::Key(key) if history.is_some() && (key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat) => {
                let view = history.as_mut().expect("history is open");
                match key.code {
                    KeyCode::Esc | KeyCode::Right => history = None,
                    KeyCode::Up => view.selected = view.selected.saturating_sub(1),
                    KeyCode::Down => view.selected = (view.selected + 1).min(view.sessions.len().saturating_sub(1)),
                    KeyCode::Home => view.selected = 0,
                    KeyCode::End => view.selected = view.sessions.len().saturating_sub(1),
                    KeyCode::Enter => {
                        if let Some(session) = view.sessions.get(view.selected) {
                            let id = &session.id;
                            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                                let tab = &mut tabs[active];
                                let path = tab.queue_path.with_extension("switch");
                                match fs::write(&path, id).and_then(|_| tab.writer.write_all(b"\x1b[17~")).and_then(|_| tab.writer.flush()) {
                                    Ok(()) => history = None,
                                    Err(error) => view.error = Some(format!("  Could not open session: {error}")),
                                }
                            } else {
                                view.error = Some("  This session has an invalid identifier.".into());
                            }
                        }
                    }
                    _ => {}
                }
                dirty = true;
            }
            Event::Mouse(_) | Event::Paste(_) if history.is_some() => {}
            Event::Key(key)
                if new_task.is_some()
                    && (key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat) =>
            {
                let mut task = new_task.take().expect("task composer is open");
                if key.code == KeyCode::F(12) {
                    // The close button dismisses the whole task dialog.
                } else if key.code == KeyCode::Esc {
                    if task.choosing {
                        task.choosing = false;
                        task.error = None;
                        new_task = Some(task);
                    }
                } else if task.choosing && !tabs.iter().any(|tab| tab.id == task.origin_id) {
                    task.error = Some("The original session closed. Press Esc to cancel.".into());
                    new_task = Some(task);
                } else if task.choosing {
                    let origin = tabs
                        .iter()
                        .position(|tab| tab.id == task.origin_id)
                        .expect("origin checked");
                    match key.code {
                        KeyCode::Char('1') => {
                            tabs[origin].queued.push_back(task.prompt);
                        }
                        KeyCode::Char('2') if tabs.len() < 6 => {
                            let cwd = tabs[origin].status["folder"].as_str().map(PathBuf::from);
                            let result = cwd
                                .ok_or_else(|| io::Error::other("Wait until the session is ready."))
                                .and_then(|cwd| parallel_worktree(&cwd));
                            match result {
                                Ok(path) => {
                                    match open_tab(next_id, width, height, &path, &approved_folders)
                                    {
                                        Ok(mut tab) => {
                                            tab.queued.push_back(task.prompt);
                                            tabs.push(tab);
                                            next_id += 1;
                                            active = tabs.len() - 1;
                                        }
                                        Err(error) => {
                                            task.error = Some(format!(
                                                "Could not open session: {error}. Worktree: {}",
                                                path.display()
                                            ));
                                            new_task = Some(task);
                                        }
                                    }
                                }
                                Err(error) => {
                                    task.error = Some(error.to_string());
                                    new_task = Some(task);
                                }
                            }
                        }
                        KeyCode::Char('2') => {
                            task.error = Some("Close a tab before opening another session.".into());
                            new_task = Some(task);
                        }
                        _ => new_task = Some(task),
                    }
                } else {
                    match key.code {
                        KeyCode::Enter if !task.prompt.trim().is_empty() => task.choosing = true,
                        KeyCode::Backspace => {
                            task.prompt.pop();
                        }
                        KeyCode::Char(c)
                            if !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                                && task.prompt.len() < 8192 =>
                        {
                            task.prompt.push(c)
                        }
                        _ => {}
                    }
                    new_task = Some(task);
                }
                dirty = true;
            }
            Event::Paste(text) if new_task.is_some() => {
                if let Some(task) = new_task.as_mut() {
                    if !task.choosing && task.prompt.len() + text.len() <= 8192 {
                        task.prompt.push_str(&text.replace(['\r', '\n'], " "));
                    }
                }
                dirty = true;
            }
            Event::Mouse(_) if new_task.is_some() => {}
            Event::Resize(_, _) => {
                (width, height, side) = dimensions()?;
                for tab in &mut tabs {
                    tab.resize(width, height)?;
                }
                execute!(io::stdout(), Clear(ClearType::All))?;
                dirty = true;
            }
            Event::Key(key)
                if (key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat)
                    && key.code == KeyCode::Left && key.modifiers == KeyModifiers::NONE
                    && tabs[active].status["idle"].as_bool() == Some(true)
                    && at_prompt_start(tabs[active].parser.screen(), width) =>
            {
                history = Some(match crate::list_managed_sessions() {
                    Ok(sessions) => SessionHistory { sessions, selected: 0, error: None },
                    Err(error) => SessionHistory { sessions: Vec::new(), selected: 0, error: Some(format!("  Could not load sessions: {error}")) },
                });
                dirty = true;
            }
            Event::Key(key)
                if (key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat)
                    && key.code == KeyCode::Char('t')
                    && key.modifiers.contains(KeyModifiers::ALT) =>
            {
                new_task = Some(NewTask {
                    origin_id: tabs[active].id,
                    prompt: String::new(),
                    choosing: false,
                    error: None,
                });
                dirty = true;
            }
            Event::Key(key)
                if (key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat)
                    && key.code == KeyCode::Char('n')
                    && key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if tabs.len() < 6 {
                    for tab in &mut tabs {
                        tab.update_status();
                    }
                    collect_approved_folders(&tabs, &mut approved_folders);
                    let folder = tabs[active].status["folder"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or(env::current_dir()?);
                    tabs.push(open_tab(
                        next_id,
                        width,
                        height,
                        &folder,
                        &approved_folders,
                    )?);
                    next_id += 1;
                    active = tabs.len() - 1;
                    dirty = true;
                }
            }
            Event::Key(key)
                if (key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat)
                    && !tabs[active].queued.is_empty()
                    && (key.code == KeyCode::F(3)
                        || (key.code == KeyCode::Char('d')
                            && key.modifiers.contains(KeyModifiers::CONTROL))) => {}
            Event::Key(key)
                if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat =>
            {
                let tab = &mut tabs[active];
                tab.parser.screen_mut().set_scrollback(0);
                tab.writer
                    .write_all(&key_bytes(key, tab.parser.screen().application_cursor()))?;
                tab.writer.flush()?;
            }
            Event::Paste(text) => {
                let tab = &mut tabs[active];
                if tab.parser.screen().bracketed_paste() {
                    tab.writer.write_all(b"\x1b[200~")?;
                }
                tab.writer.write_all(text.as_bytes())?;
                if tab.parser.screen().bracketed_paste() {
                    tab.writer.write_all(b"\x1b[201~")?;
                }
                tab.writer.flush()?;
            }
            Event::Mouse(m)
                if m.row == 0 && matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) =>
            {
                let (slots, new_button) = header_layout(tabs.len(), active, width + side);
                let compact = if side == 0 {
                    compact_actions(&slots, new_button, width)
                } else {
                    Vec::new()
                };
                if let Some((_, _, action, _)) = compact
                    .iter()
                    .find(|(start, end, _, _)| m.column >= *start && m.column < *end)
                {
                    match action {
                        CompactAction::Task => {
                            new_task = Some(NewTask {
                                origin_id: tabs[active].id,
                                prompt: String::new(),
                                choosing: false,
                                error: None,
                            });
                            dirty = true;
                        }
                        CompactAction::Theme | CompactAction::Model | CompactAction::Menu
                            if tabs[active].status["idle"].as_bool() == Some(true) =>
                        {
                            let bytes: &[u8] = match action {
                                CompactAction::Theme => b"\x1bOQ",
                                CompactAction::Model => b"\x1b[15~",
                                _ => b"\t",
                            };
                            tabs[active].writer.write_all(bytes)?;
                            tabs[active].writer.flush()?;
                        }
                        _ => {}
                    }
                } else if let Some(slot) = slots
                    .iter()
                    .find(|slot| m.column >= slot.start && m.column < slot.start + slot.width)
                {
                    let selected = slot.index;
                    if m.column == slot.start + slot.width - 2
                        && tabs[selected].status["idle"].as_bool() == Some(true)
                        && tabs[selected].queued.is_empty()
                    {
                        tabs[selected].writer.write_all(b"\x1bOR")?;
                        tabs[selected].writer.flush()?;
                    } else {
                        active = selected;
                    }
                    dirty = true;
                } else if new_button.is_some_and(|(start, end)| m.column >= start && m.column < end)
                    && tabs.len() < 6
                {
                    for tab in &mut tabs {
                        tab.update_status();
                    }
                    collect_approved_folders(&tabs, &mut approved_folders);
                    let folder = tabs[active].status["folder"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or(env::current_dir()?);
                    tabs.push(open_tab(
                        next_id,
                        width,
                        height,
                        &folder,
                        &approved_folders,
                    )?);
                    next_id += 1;
                    active = tabs.len() - 1;
                    dirty = true;
                }
            }
            Event::Mouse(m)
                if side > 0 && m.column > width && (m.row == 11 || m.row == 12)
                    && matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) =>
            {
                if let Some(folder) = tabs[active].status["folder"].as_str() {
                    let _ = reveal_path(Path::new(folder));
                }
            }
            Event::Mouse(m)
                if side > 0
                    && m.column > width
                    && m.row == 4
                    && matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) =>
            {
                new_task = Some(NewTask {
                    origin_id: tabs[active].id,
                    prompt: String::new(),
                    choosing: false,
                    error: None,
                });
                dirty = true;
            }
            Event::Mouse(m)
                if side > 0
                    && m.column > width
                    && (m.row == 2 || m.row == 3 || m.row == 14)
                    && matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
                    && tabs[active].status["idle"].as_bool() == Some(true) =>
            {
                let tab = &mut tabs[active];
                tab.writer.write_all(match m.row {
                    2 => b"\t",
                    3 => b"\x1bOQ",
                    _ => b"\x1b[15~",
                })?;
                tab.writer.flush()?;
            }
            Event::Mouse(m) if m.row > 0 && m.column < width => {
                dirty = true;
                let tab = &mut tabs[active];
                if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
                    if let Some(folder) = tab.status["folder"].as_str() {
                        if let Some(path) = clicked_file_path(tab.parser.screen(), width, m.column, m.row - 1, Path::new(folder)) {
                            let _ = reveal_path(&path);
                            continue;
                        }
                    }
                }
                if matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
                    && tab.status["idle"].as_bool() == Some(true)
                {
                    if let Some(bytes) =
                        input_click_steps(tab.parser.screen(), width, m.column, m.row - 1)
                    {
                        tab.writer.write_all(&bytes)?;
                        tab.writer.flush()?;
                    }
                }
                if tab.parser.screen().mouse_protocol_mode() == vt100::MouseProtocolMode::None {
                    let offset = tab.parser.screen().scrollback();
                    match m.kind {
                        MouseEventKind::ScrollUp => tab
                            .parser
                            .screen_mut()
                            .set_scrollback(offset.saturating_add(3)),
                        MouseEventKind::ScrollDown => tab
                            .parser
                            .screen_mut()
                            .set_scrollback(offset.saturating_sub(3)),
                        _ => {}
                    }
                }
                let button = match m.kind {
                    MouseEventKind::Down(MouseButton::Left)
                    | MouseEventKind::Up(MouseButton::Left) => Some(0),
                    MouseEventKind::ScrollUp => Some(64),
                    MouseEventKind::ScrollDown => Some(65),
                    _ => None,
                };
                if let Some(b) = button {
                    if tab.parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None {
                        write!(
                            tab.writer,
                            "\x1b[<{};{};{}{}",
                            b,
                            m.column + 1,
                            m.row,
                            if matches!(m.kind, MouseEventKind::Up(_)) {
                                'm'
                            } else {
                                'M'
                            }
                        )?;
                        tab.writer.flush()?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn history_shortcut_only_at_prompt_start() {
        let mut parser = vt100::Parser::new(4, 80, 0);
        parser.process(b"clawie \xe2\x80\xba ");
        assert!(super::at_prompt_start(parser.screen(), 80));
        parser.process(b"hello");
        assert!(!super::at_prompt_start(parser.screen(), 80));
        parser.process(b"\x1b[1Gnot a prompt");
        assert!(!super::at_prompt_start(parser.screen(), 80));
    }
    use super::header_layout;
    #[test]
    fn clicking_an_existing_path_resolves_it_in_the_workspace() {
        let root = std::env::temp_dir().join(format!("clawie-click-path-{}", std::process::id()));
        std::fs::create_dir_all(root.join("site")).unwrap();
        std::fs::write(root.join("site/index.html"), "hello").unwrap();
        let mut parser = vt100::Parser::new(5, 80, 0);
        parser.process(b"Created `site/index.html`\r\n");
        assert_eq!(super::clicked_file_path(parser.screen(), 80, 12, 0, &root), Some(root.join("site/index.html").canonicalize().unwrap()));
        assert_eq!(super::clicked_file_path(parser.screen(), 80, 2, 0, &root), None);
        std::fs::create_dir_all(root.join("my site")).unwrap();
        std::fs::write(root.join("my site/index.html"), "hello").unwrap();
        let mut quoted = vt100::Parser::new(5, 80, 0);
        quoted.process(b"Created `my site/index.html`\r\n");
        assert_eq!(super::clicked_file_path(quoted.screen(), 80, 16, 0, &root), Some(root.join("my site/index.html").canonicalize().unwrap()));
        let _ = std::fs::remove_dir_all(root);
    }
    #[test]
    fn mcp_sidebar_only_shows_connected_servers() {
        let pending = serde_json::json!({"servers": ["failed"], "pending": ["failed"]});
        assert!(super::connected_mcp_sidebar_lines(&pending).is_empty());
        let mixed = serde_json::json!({"servers": ["working", "failed"], "pending": ["failed"]});
        assert_eq!(super::connected_mcp_sidebar_lines(&mixed), vec!["── MCP servers ──────────", "  ● working"]);
        assert!(super::connected_mcp_sidebar_lines(&serde_json::json!({})).is_empty());
    }
    #[test]
    fn new_session_plus_keeps_a_five_cell_click_target() {
        let (slots, button) = super::header_layout(1, 0, 80);
        let (start, end) = button.expect("new session button");
        assert_eq!(end - start, 5);
        assert_eq!(
            start,
            slots.last().unwrap().start + slots.last().unwrap().width
        );
        let actions = super::compact_actions(&slots, button, 80);
        assert_eq!(actions.first().unwrap().0, end);
    }

    #[test]
    fn compact_toolbar_fits_and_has_distinct_mouse_targets() {
        let (slots, button) = super::header_layout(1, 0, 80);
        let actions = super::compact_actions(&slots, button, 80);
        assert_eq!(
            actions
                .iter()
                .map(|(_, _, action, _)| *action)
                .collect::<Vec<_>>(),
            vec![
                super::CompactAction::Task,
                super::CompactAction::Theme,
                super::CompactAction::Model,
                super::CompactAction::Menu
            ]
        );
        assert!(actions.windows(2).all(|pair| pair[0].1 == pair[1].0));
        assert!(actions.last().unwrap().1 <= 80);
    }

    #[test]
    fn clicking_prompt_moves_cursor_without_affecting_other_rows() {
        let mut parser = vt100::Parser::new(10, 80, 10);
        parser.process("clawie › hello".as_bytes());
        assert_eq!(
            super::input_click_steps(parser.screen(), 80, 11, 0),
            Some(b"\x1b[D\x1b[D\x1b[D".to_vec())
        );
        assert_eq!(super::input_click_steps(parser.screen(), 80, 11, 1), None);
        let mut accented = vt100::Parser::new(10, 80, 10);
        accented.process("clawie › café".as_bytes());
        assert_eq!(
            super::input_click_steps(accented.screen(), 80, 11, 0),
            Some(b"\x1b[D\x1b[D".to_vec())
        );
        let mut wide = vt100::Parser::new(10, 80, 10);
        wide.process("clawie › 猫a".as_bytes());
        assert_eq!(
            super::input_click_steps(wide.screen(), 80, 10, 0),
            Some(b"\x1b[D\x1b[D".to_vec())
        );
    }
    #[test]
    fn long_prompt_preview_keeps_the_end_visible() {
        assert_eq!(super::clipped_tail("abcdefgh", 5), "…efgh");
        assert_eq!(super::clipped_tail("short", 5), "short");
        assert_eq!(super::clipped_tail("猫abc", 4), "…abc");
    }

    #[test]
    fn parallel_worktree_starts_from_commit_without_changing_dirty_workspace() {
        use std::{
            fs,
            process::Command,
            time::{SystemTime, UNIX_EPOCH},
        };
        let root = std::env::temp_dir().join(format!(
            "clawie-parallel-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = root.join("project");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        git(&["init"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        fs::write(repo.join("file.txt"), "committed").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-m", "base"]);
        fs::write(repo.join("file.txt"), "local changes").unwrap();
        let worktree = super::parallel_worktree(&repo).unwrap();
        assert_eq!(
            fs::read_to_string(worktree.join("file.txt")).unwrap(),
            "committed"
        );
        assert_eq!(
            fs::read_to_string(repo.join("file.txt")).unwrap(),
            "local changes"
        );
        let remove = Command::new("git")
            .current_dir(&repo)
            .args(["worktree", "remove", "--force"])
            .arg(&worktree)
            .status()
            .unwrap();
        assert!(remove.success());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tab_hit_regions_track_visible_tabs_and_keep_new_button_separate() {
        let (slots, button) = header_layout(3, 1, 120);
        assert_eq!(
            slots.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(slots
            .windows(2)
            .all(|pair| pair[0].start + pair[0].width == pair[1].start));
        assert_eq!(
            button.unwrap().0,
            slots.last().unwrap().start + slots.last().unwrap().width
        );
        let (small, _) = header_layout(6, 5, 32);
        assert!(small.iter().any(|slot| slot.index == 5));
        assert!(small.last().unwrap().start + small.last().unwrap().width <= 32);
    }
}
