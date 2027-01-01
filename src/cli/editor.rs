//! The input line of the REPL.
//!
//! [`Buffer`] holds the text and knows how to edit it, `layout` decides where each character
//! goes on the screen, and [`Editor::read`] connects both to the terminal. Text may span several
//! lines and contain any Unicode.

use anyhow::Result;
use console::style;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use std::io::{self, Write};
use std::path::PathBuf;
use unicode_width::UnicodeWidthChar;

const MAX_SUGGESTIONS: usize = 6;
const MAX_HISTORY: usize = 500;

/// Text with a cursor. The cursor is a byte offset that is always on a character boundary.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Buffer {
    text: String,
    cursor: usize,
}

impl Buffer {
    pub fn set(&mut self, text: &str) {
        self.text = text.to_string();
        self.cursor = self.text.len();
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn left(&self) -> usize {
        let before = self.text[..self.cursor].chars().next_back();
        self.cursor - before.map_or(0, char::len_utf8)
    }

    fn right(&self) -> usize {
        let after = self.text[self.cursor..].chars().next();
        self.cursor + after.map_or(0, char::len_utf8)
    }

    fn word_left(&self) -> usize {
        let before = self.text[..self.cursor].trim_end();
        before
            .rfind(char::is_whitespace)
            .map_or(0, |i| self.text.ceil_char_boundary(i + 1))
    }

    fn word_right(&self) -> usize {
        let after = &self.text[self.cursor..];
        let word = after.len() - after.trim_start().len();
        let end = after[word..].find(char::is_whitespace);
        end.map_or(self.text.len(), |i| self.cursor + word + i)
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        let next = self.text[self.cursor..].find('\n');
        next.map_or(self.text.len(), |i| self.cursor + i)
    }

    /// Delete between the cursor and `to`.
    fn delete_to(&mut self, to: usize) {
        let range = self.cursor.min(to)..self.cursor.max(to);
        self.cursor = range.start;
        self.text.drain(range);
    }

    /// Move one line up or down, keeping the column. False if there is no such line.
    fn move_line(&mut self, down: bool) -> bool {
        let column = self.text[self.line_start()..self.cursor].chars().count();
        let start = if down {
            match self.line_end() {
                end if end == self.text.len() => return false,
                end => end + 1,
            }
        } else {
            match self.line_start() {
                0 => return false,
                start => self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1),
            }
        };
        let line = self.text[start..].split('\n').next().unwrap_or("");
        let offset = line
            .char_indices()
            .nth(column)
            .map_or(line.len(), |(i, _)| i);
        self.cursor = start + offset;
        true
    }

    /// The word being typed, if it starts with `@`: `(start, text after the @)`.
    fn mention(&self) -> Option<(usize, &str)> {
        let before = &self.text[..self.cursor];
        let start = before
            .rfind(char::is_whitespace)
            .map_or(0, |i| before.ceil_char_boundary(i + 1));
        Some((start, before[start..].strip_prefix('@')?))
    }
}

/// Screen rows for `text`, and the cursor as `(row, column)`. The first row starts at column
/// `indent`, after the prompt.
fn layout(text: &str, cursor: usize, indent: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let mut rows = vec![String::new()];
    let mut column = indent;
    let mut position = (0, indent);
    for (i, c) in text.char_indices() {
        if i == cursor {
            position = (rows.len() - 1, column);
        }
        if c == '\n' {
            rows.push(String::new());
            column = 0;
            continue;
        }
        let shown = if c.is_control() { ' ' } else { c };
        let size = shown.width().unwrap_or(0);
        if column + size > width {
            rows.push(String::new());
            column = 0;
            if i == cursor {
                position = (rows.len() - 1, 0);
            }
        }
        rows.last_mut().expect("never empty").push(shown);
        column += size;
    }
    if cursor >= text.len() {
        if column >= width {
            rows.push(String::new());
            column = 0;
        }
        position = (rows.len() - 1, column);
    }
    (rows, position)
}

pub enum Input {
    Text(String),
    Exit,
}

/// What to insert, and what it means.
pub type Suggestion = (String, String);

pub struct Editor {
    history: Vec<String>,
    file: Option<PathBuf>,
    /// Workspace files for `@` completion, listed when first needed.
    files: Option<Vec<String>>,
    /// Text the next input starts with.
    pub draft: String,
}

impl Editor {
    /// `resumed` holds earlier requests of a resumed session.
    pub fn new(resumed: Vec<String>) -> Self {
        let file = crate::config::get_state_dir()
            .ok()
            .map(|dir| dir.join("history.jsonl"));
        let saved = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok());
        let mut history: Vec<String> = saved
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        history.retain(|h| !resumed.contains(h));
        history.extend(resumed);
        Self {
            history,
            file,
            files: None,
            draft: String::new(),
        }
    }

    pub fn remember(&mut self, text: &str) {
        if text.trim().is_empty() || self.history.last().is_some_and(|h| h == text) {
            return;
        }
        self.history.push(text.to_string());
        let excess = self.history.len().saturating_sub(MAX_HISTORY);
        self.history.drain(..excess);
        if let Some(file) = &self.file {
            let lines: Vec<String> = self
                .history
                .iter()
                .map(|h| serde_json::json!(crate::core::persistence::redact_secrets(h)).to_string())
                .collect();
            let text = lines.join("\n") + "\n";
            let _ = crate::config::write_private(file, text.as_bytes());
        }
    }

    /// Read one request. `prompt` may contain colors.
    pub async fn read(
        &mut self,
        prompt: &str,
        commands: impl Fn(&str) -> Vec<Suggestion>,
    ) -> Result<Input> {
        let _raw = RawMode::enable()?;
        let mut view = View::new(prompt);
        let mut buffer = Buffer::default();
        buffer.set(&std::mem::take(&mut self.draft));
        let mut selected: Option<usize> = None;
        let mut dismissed = false;
        let mut leaving = false;
        // Position in the history, and what was typed before going there.
        let mut browsing: Option<(usize, String)> = None;

        loop {
            let suggestions = if dismissed || browsing.is_some() {
                Vec::new()
            } else if let Some((_, partial)) = buffer.mention() {
                let partial = partial.to_string();
                self.matching_files(&partial)
            } else if buffer.text.starts_with('/') && !buffer.text.contains('\n') {
                commands(&buffer.text)
            } else {
                Vec::new()
            };
            selected = selected.filter(|&i| i < suggestions.len());
            let hint = if leaving {
                "Press Ctrl+C again to exit"
            } else {
                ""
            };
            view.draw(&buffer, &suggestions, selected, hint)?;

            let event = tokio::task::spawn_blocking(crossterm::event::read).await??;
            let was_leaving = std::mem::take(&mut leaving);
            let key = match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => key,
                Event::Paste(text) => {
                    buffer.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
                    browsing = None;
                    dismissed = false;
                    continue;
                }
                Event::Resize(..) => {
                    view.resized();
                    continue;
                }
                _ => continue,
            };
            let KeyEvent {
                code, modifiers, ..
            } = key;
            let ctrl = modifiers.contains(KeyModifiers::CONTROL);
            let alt = modifiers.contains(KeyModifiers::ALT);
            let shift = modifiers.contains(KeyModifiers::SHIFT);

            match code {
                KeyCode::Char('c') if ctrl => {
                    if !buffer.text.is_empty() {
                        buffer = Buffer::default();
                    } else if was_leaving {
                        view.erase()?;
                        return Ok(Input::Exit);
                    } else {
                        leaving = true;
                    }
                }
                KeyCode::Char('d') if ctrl => {
                    if buffer.text.is_empty() {
                        view.erase()?;
                        return Ok(Input::Exit);
                    }
                    buffer.delete_to(buffer.right());
                }
                KeyCode::Char('l') if ctrl => view.clear_screen()?,
                KeyCode::Char('a') if ctrl => buffer.cursor = buffer.line_start(),
                KeyCode::Char('e') if ctrl => buffer.cursor = buffer.line_end(),
                KeyCode::Char('u') if ctrl => buffer.delete_to(buffer.line_start()),
                KeyCode::Char('k') if ctrl => buffer.delete_to(buffer.line_end()),
                KeyCode::Char('w') if ctrl => buffer.delete_to(buffer.word_left()),
                KeyCode::Char('j') if ctrl => buffer.insert("\n"),
                KeyCode::Backspace if alt || ctrl => buffer.delete_to(buffer.word_left()),
                KeyCode::Char('b') if alt => buffer.cursor = buffer.word_left(),
                KeyCode::Char('f') if alt => buffer.cursor = buffer.word_right(),
                KeyCode::Left if ctrl || alt => buffer.cursor = buffer.word_left(),
                KeyCode::Right if ctrl || alt => buffer.cursor = buffer.word_right(),
                KeyCode::Char(c) if !ctrl => {
                    buffer.insert(c.encode_utf8(&mut [0; 4]));
                    selected = None;
                    dismissed = false;
                    browsing = None;
                }
                KeyCode::Backspace => {
                    buffer.delete_to(buffer.left());
                    selected = None;
                    dismissed = false;
                    browsing = None;
                }
                KeyCode::Delete => buffer.delete_to(buffer.right()),
                KeyCode::Left => buffer.cursor = buffer.left(),
                KeyCode::Right => buffer.cursor = buffer.right(),
                KeyCode::Home => buffer.cursor = buffer.line_start(),
                KeyCode::End => buffer.cursor = buffer.line_end(),
                KeyCode::Up | KeyCode::Down if !suggestions.is_empty() => {
                    let count = suggestions.len();
                    selected = Some(match (code, selected) {
                        (KeyCode::Down, None) => 0,
                        (KeyCode::Down, Some(i)) => (i + 1) % count,
                        (_, None) => count - 1,
                        (_, Some(i)) => (i + count - 1) % count,
                    });
                }
                KeyCode::Up if !buffer.move_line(false) => {
                    let position = browsing.as_ref().map_or(self.history.len(), |b| b.0);
                    if position > 0 {
                        let draft = browsing.take().map_or(buffer.text.clone(), |b| b.1);
                        buffer.set(&self.history[position - 1]);
                        browsing = Some((position - 1, draft));
                    }
                }
                KeyCode::Down if !buffer.move_line(true) => {
                    if let Some((position, draft)) = browsing.take() {
                        if position + 1 < self.history.len() {
                            buffer.set(&self.history[position + 1]);
                            browsing = Some((position + 1, draft));
                        } else {
                            buffer.set(&draft);
                        }
                    }
                }
                KeyCode::Tab if !suggestions.is_empty() => {
                    accept(&mut buffer, &suggestions[selected.unwrap_or(0)].0);
                    selected = None;
                }
                KeyCode::Esc => {
                    dismissed = true;
                    selected = None;
                }
                KeyCode::Enter if alt || shift => buffer.insert("\n"),
                KeyCode::Enter if buffer.text[..buffer.cursor].ends_with('\\') => {
                    buffer.delete_to(buffer.left());
                    buffer.insert("\n");
                }
                KeyCode::Enter => {
                    if let Some(i) = selected.take() {
                        let is_mention = buffer.mention().is_some();
                        accept(&mut buffer, &suggestions[i].0);
                        if is_mention {
                            continue;
                        }
                    }
                    view.erase()?;
                    let text = buffer.text.trim().to_string();
                    self.remember(&text);
                    return Ok(Input::Text(text));
                }
                _ => {}
            }
        }
    }

    fn matching_files(&mut self, partial: &str) -> Vec<Suggestion> {
        let files = self.files.get_or_insert_with(|| {
            ignore::WalkBuilder::new(".")
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .take(20_000)
                .map(|e| e.path().to_string_lossy().trim_start_matches("./").into())
                .collect()
        });
        rank_files(files, partial)
    }

    /// Files may have changed; list them again when needed.
    pub fn refresh_files(&mut self) {
        self.files = None;
    }
}

/// Files matching what was typed, those whose name starts with it first.
fn rank_files(files: &[String], partial: &str) -> Vec<Suggestion> {
    let partial = partial.to_lowercase();
    let mut found: Vec<(usize, &String)> = files
        .iter()
        .filter_map(|path| {
            let lower = path.to_lowercase();
            let name = lower.rsplit('/').next().unwrap_or(&lower);
            let rank = if lower.starts_with(&partial) || name.starts_with(&partial) {
                0
            } else if name.contains(&partial) {
                1
            } else if lower.contains(&partial) {
                2
            } else {
                return None;
            };
            Some((rank * 10_000 + path.len(), path))
        })
        .collect();
    found.sort();
    found
        .into_iter()
        .take(30)
        .map(|(_, path)| (format!("@{path}"), String::new()))
        .collect()
}

/// Replace what was typed with a suggestion.
fn accept(buffer: &mut Buffer, choice: &str) {
    let mention = buffer.mention().map(|(start, _)| start);
    match mention {
        Some(start) => {
            buffer.delete_to(start);
            buffer.insert(choice);
            buffer.insert(" ");
        }
        None => buffer.set(choice),
    }
}

struct RawMode;

impl RawMode {
    fn enable() -> Result<Self> {
        terminal::enable_raw_mode()?;
        print!("\x1b[?2004h"); // bracketed paste
        io::stdout().flush()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        print!("\x1b[?2004l");
        let _ = io::stdout().flush();
        let _ = terminal::disable_raw_mode();
    }
}

/// What is on the screen, so that it can be replaced.
struct View<'a> {
    prompt: &'a str,
    indent: usize,
    /// Rows between the top of the prompt and the cursor.
    cursor_row: usize,
}

impl<'a> View<'a> {
    fn new(prompt: &'a str) -> Self {
        Self {
            prompt,
            indent: console::measure_text_width(prompt),
            cursor_row: 0,
        }
    }

    fn to_top(&self) -> String {
        let up = match self.cursor_row {
            0 => String::new(),
            n => format!("\x1b[{n}A"),
        };
        format!("{up}\r\x1b[J")
    }

    fn erase(&mut self) -> io::Result<()> {
        print!("{}", self.to_top());
        self.cursor_row = 0;
        io::stdout().flush()
    }

    fn clear_screen(&mut self) -> io::Result<()> {
        print!("\x1b[2J\x1b[H");
        self.cursor_row = 0;
        io::stdout().flush()
    }

    /// The terminal re-wrapped our rows, so their number is unknown. Start on a fresh line.
    fn resized(&mut self) {
        print!("\r\x1b[J");
        self.cursor_row = 0;
    }

    fn draw(
        &mut self,
        buffer: &Buffer,
        suggestions: &[Suggestion],
        selected: Option<usize>,
        hint: &str,
    ) -> io::Result<()> {
        let (width, height) = terminal::size().unwrap_or((80, 24));
        let (width, height) = ((width as usize).max(20), (height as usize).max(6));
        let (rows, (row, column)) = layout(&buffer.text, buffer.cursor, self.indent, width);

        let below = suggestion_rows(suggestions, selected, width);
        // Show the part of long input that is around the cursor.
        let room = height.saturating_sub(below.len() + 2).max(1);
        let first = (row + 1).saturating_sub(room);
        let last = rows.len().min(first + room);

        let mut out = self.to_top();
        for (i, text) in rows[first..last].iter().enumerate() {
            if i > 0 {
                out.push_str("\r\n");
            }
            if first + i == 0 {
                out.push_str(self.prompt);
            }
            out.push_str(text);
        }
        let mut lines = last - first;
        for text in below.iter().map(String::as_str).chain(
            (!hint.is_empty())
                .then(|| style(hint).dim().to_string())
                .as_deref(),
        ) {
            out.push_str("\r\n");
            out.push_str(text);
            lines += 1;
        }
        self.cursor_row = row - first;
        match lines - 1 - self.cursor_row {
            0 => {}
            n => out.push_str(&format!("\x1b[{n}A")),
        }
        out.push('\r');
        if column > 0 {
            out.push_str(&format!("\x1b[{column}C"));
        }
        print!("{out}");
        io::stdout().flush()
    }
}

fn suggestion_rows(
    suggestions: &[Suggestion],
    selected: Option<usize>,
    width: usize,
) -> Vec<String> {
    if suggestions.is_empty() {
        return Vec::new();
    }
    let first = (selected.unwrap_or(0) + 1).saturating_sub(MAX_SUGGESTIONS);
    let shown = suggestions
        .iter()
        .enumerate()
        .skip(first)
        .take(MAX_SUGGESTIONS);
    let mut rows: Vec<String> = shown
        .map(|(i, (name, about))| {
            let line = if about.is_empty() {
                format!("    {name}")
            } else {
                format!("    {name:<16} {about}")
            };
            let line = console::truncate_str(&line, width - 1, "…").into_owned();
            if selected == Some(i) {
                style(line).cyan().bold().to_string()
            } else {
                style(line).color256(246).to_string()
            }
        })
        .collect();
    let more = suggestions.len().saturating_sub(MAX_SUGGESTIONS);
    let more = if more > 0 {
        format!(" · {} in total", suggestions.len())
    } else {
        String::new()
    };
    let help = format!("    ↑↓ choose · Tab complete · Esc close{more}");
    let help = console::truncate_str(&help, width - 1, "…").into_owned();
    rows.push(style(help).dim().to_string());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(text: &str) -> Buffer {
        let mut b = Buffer::default();
        b.set(text);
        b
    }

    #[test]
    fn edits_any_unicode() {
        let mut b = buffer("é日");
        b.insert("a");
        assert_eq!(b.text, "é日a");
        b.cursor = b.left();
        b.delete_to(b.left());
        assert_eq!(b.text, "éa");
        b.delete_to(b.right());
        assert_eq!((b.text.as_str(), b.cursor), ("é", 2));
    }

    #[test]
    fn moves_and_deletes_by_word_and_line() {
        let mut b = buffer("one two\nthrée four");
        b.delete_to(b.word_left());
        assert_eq!(b.text, "one two\nthrée ");
        b.cursor = b.word_left();
        assert_eq!(b.cursor, 8);
        assert_eq!(b.word_right(), "one two\nthrée".len());
        b.cursor = b.right();
        assert!(b.move_line(false));
        assert_eq!(b.cursor, 1);
        assert!(!b.move_line(false));
        b.cursor = b.line_end();
        assert!(b.move_line(true));
        assert_eq!(b.cursor, b.text.len());
    }

    #[test]
    fn wraps_by_display_width() {
        assert_eq!(layout("", 0, 4, 10), (vec!["".into()], (0, 4)));
        let (rows, cursor) = layout("abcdefgh", 8, 4, 10);
        assert_eq!((rows, cursor), (vec!["abcdef".into(), "gh".into()], (1, 2)));
        let (rows, cursor) = layout("日本語", 3, 0, 5);
        assert_eq!((rows, cursor), (vec!["日本".into(), "語".into()], (0, 2)));
        // A full row moves the cursor to the next one.
        assert_eq!(layout("ab", 2, 0, 2).1, (1, 0));
        assert_eq!(layout("a\nb", 3, 5, 80).1, (1, 1));
    }

    #[test]
    fn completes_file_names() {
        let files: Vec<String> = ["src/main.rs", "docs/domain.md", "main.py"]
            .map(String::from)
            .into();
        let names: Vec<String> = rank_files(&files, "main")
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(names, ["@main.py", "@src/main.rs", "@docs/domain.md"]);

        let mut b = buffer("look at @ma");
        assert_eq!(b.mention(), Some((8, "ma")));
        accept(&mut b, "@main.py");
        assert_eq!(b.text, "look at @main.py ");
        assert_eq!(buffer("a@b").mention(), None);
    }
}
