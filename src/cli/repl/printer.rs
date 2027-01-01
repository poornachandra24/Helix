//! Live display of a turn: the answer as it arrives, and a spinner while there is work.

use console::style;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;
use unicode_width::UnicodeWidthChar;

use super::display::{self, Speaker, content_width};
use crate::cli::steer::Steering;
use crate::core::progress::Progress;
use crate::tools::scope::is_prompting;

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const CLEAR_LINE: &str = "\r\x1B[K";

/// Show everything the turn reports until nobody can report any more.
pub async fn show_turn(mut progress: UnboundedReceiver<Progress>, steering: Arc<Steering>) {
    let mut printer = Printer::new(steering);
    let mut ticks = tokio::time::interval(Duration::from_millis(80));
    loop {
        // A question to the user owns the terminal; reports wait in the channel.
        while is_prompting() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        tokio::select! {
            report = progress.recv() => match report {
                Some(report) => printer.show(report),
                None => break,
            },
            _ = ticks.tick() => if !is_prompting() {
                printer.tick();
            },
        }
    }
    printer.finish();
}

struct Printer {
    steering: Arc<Steering>,
    started: Instant,
    answer: String,
    stream: StreamBox,
    busy: bool,
    status: String,
    frame: usize,
    reasoning: bool,
    /// Lines that arrived while the answer's box was open, shown below it.
    notes: Vec<String>,
}

impl Printer {
    fn new(steering: Arc<Steering>) -> Self {
        Self {
            steering,
            started: Instant::now(),
            answer: String::new(),
            stream: StreamBox::default(),
            busy: false,
            status: "thinking...".to_string(),
            frame: 0,
            reasoning: false,
            notes: Vec::new(),
        }
    }

    fn show(&mut self, report: Progress) {
        match report {
            Progress::Busy => self.busy = true,
            Progress::Idle => self.hide_spinner(),
            Progress::Status(text) => self.status = text,
            Progress::Note(text) if self.stream.is_open() => self.notes.push(text),
            Progress::Note(text) => println!("{CLEAR_LINE}{text}"),
            Progress::Reasoning(text) if self.stream.is_open() => self.notes.push(text),
            Progress::Reasoning(text) => {
                if !self.reasoning {
                    println!("  {}", style("▼ Thinking Process").cyan().bold());
                    self.reasoning = true;
                }
                print!("{}", style(text).dim());
            }
            Progress::Text(text) => {
                self.hide_spinner();
                if std::mem::take(&mut self.reasoning) {
                    println!();
                }
                self.stream.push(&text);
                self.answer.push_str(&text);
            }
            Progress::Restart => {
                self.stream.close();
                self.stream = StreamBox::default();
                self.answer.clear();
                self.reasoning = false;
            }
        }
        flush();
    }

    fn hide_spinner(&mut self) {
        if std::mem::take(&mut self.busy) {
            print!("{CLEAR_LINE}");
        }
    }

    /// Redraw the line with the spinner, or with the message that the user is typing.
    fn tick(&mut self) {
        if !self.stream.is_open() {
            for text in self.steering.take_unshown() {
                println!("{CLEAR_LINE}{}", sent(&text));
            }
        }
        if !self.busy {
            return;
        }
        let columns = console::Term::stdout().size().1 as usize;
        let draft = self.steering.draft().replace('\n', " ");
        if draft.is_empty() {
            let status = console::truncate_str(&self.status, columns.saturating_sub(8), "…");
            let frame = style(FRAMES[self.frame % FRAMES.len()]).cyan().bold();
            print!("\r  {frame} {} \x1B[K", style(status).dim());
            self.frame += 1;
        } else {
            let hint = "  Enter: send · Esc: clear";
            let room = columns.saturating_sub(6 + hint.len()).max(10);
            let mark = style("›").blue().bold();
            let end = end_of(&draft, room);
            print!("\r  {mark} {end}{}\x1B[K", style(hint).dim());
        }
        flush();
    }

    fn finish(mut self) {
        print!("{CLEAR_LINE}");
        self.stream.close();
        let width = content_width();
        let label = format!(" [Elapsed: {:.2}s] ", self.started.elapsed().as_secs_f32());
        let lines = self.stream.lines;
        let screen = console::Term::stdout()
            .size_checked()
            .map_or(24, |(rows, _)| rows as usize);
        let empty = self.answer.trim().is_empty();
        // What has scrolled off the screen cannot be replaced, so a long answer stays as it is.
        if lines < screen.saturating_sub(4) {
            if lines > 0 {
                print!("\x1B[{lines}A\x1B[J");
            }
            if !empty {
                display::answer(&self.answer, &label, width);
            }
        } else if !empty {
            println!("{}", Speaker::Helix.box_bottom(&label, width));
        }
        self.notes
            .extend(self.steering.take_unshown().iter().map(|text| sent(text)));
        for note in self.notes {
            println!("{note}");
        }
        flush();
    }
}

fn flush() {
    std::io::stdout().flush().ok();
}

fn sent(text: &str) -> String {
    let mark = style("› You:").blue().bold();
    format!("  {mark} {}", text.replace('\n', " "))
}

/// As much of the end of `text` as fits into `room` columns.
fn end_of(text: &str, room: usize) -> &str {
    let mut width = 0;
    let too_wide = text.char_indices().rev().find(|(_, c)| {
        width += c.width().unwrap_or(0);
        width > room
    });
    match too_wide {
        Some((i, c)) => &text[i + c.len_utf8()..],
        None => text,
    }
}

/// The answer's box while the text arrives.
#[derive(Default)]
struct StreamBox {
    line: String,
    /// White space before the first word, which alone does not open the box.
    leading: String,
    /// How many lines of the terminal the box covers; 0 until it is open.
    lines: usize,
}

impl StreamBox {
    fn is_open(&self) -> bool {
        self.lines > 0
    }

    fn push(&mut self, text: &str) {
        let width = content_width();
        if !self.is_open() {
            self.leading.push_str(text);
            if text.trim().is_empty() {
                return;
            }
            self.line = std::mem::take(&mut self.leading);
            println!("{}", Speaker::Helix.box_top(width));
            self.lines = 1;
        } else {
            self.line.push_str(text);
        }
        let (finished, rest) = split_lines(&self.line, width);
        for line in &finished {
            println!("{CLEAR_LINE}{}", Speaker::Helix.box_line(line, width));
        }
        self.lines += finished.len();
        self.line = rest.to_string();
        print!("{CLEAR_LINE}{}", Speaker::Helix.open_line(&self.line));
    }

    fn close(&mut self) {
        if self.is_open() {
            let line = std::mem::take(&mut self.line);
            let line = Speaker::Helix.box_line(&line, content_width());
            println!("{CLEAR_LINE}{line}");
            self.lines += 1;
        }
    }
}

/// Split text into lines of at most `width` columns, and the last line, which can still grow.
fn split_lines(text: &str, width: usize) -> (Vec<&str>, &str) {
    let mut finished = Vec::new();
    let mut rest = text;
    loop {
        let (line, next) = match rest.split_once('\n') {
            Some((line, next)) => (line, Some(next)),
            None => (rest, None),
        };
        if let Some(at) = break_at(line, width) {
            finished.push(&rest[..at]);
            rest = &rest[at..];
        } else if let Some(next) = next {
            finished.push(line);
            rest = next;
        } else {
            return (finished, line);
        }
    }
}

/// Where a line that is too wide must be broken: after the last space that fits.
fn break_at(line: &str, width: usize) -> Option<usize> {
    let (mut used, mut space) = (0, None);
    for (i, c) in line.char_indices() {
        used += c.width().unwrap_or(0);
        if used > width && i > 0 {
            return Some(space.unwrap_or(i));
        }
        if c == ' ' {
            space = Some(i + 1);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_are_broken_at_spaces() {
        let (lines, rest) = split_lines("one two three\nfour\n\nabcdefghijkl", 8);
        assert_eq!(lines, ["one two ", "three", "four", "", "abcdefgh"]);
        assert_eq!(rest, "ijkl");
        assert_eq!(
            split_lines("日本語日本語", 4),
            (vec!["日本", "語日"], "本語")
        );
        assert_eq!(split_lines("", 8), (vec![], ""));
    }

    #[test]
    fn a_message_being_typed_shows_its_end() {
        assert_eq!(end_of("short", 10), "short");
        assert_eq!(end_of("a long message", 7), "message");
        assert_eq!(end_of("日本語", 5), "本語");
    }

    /// The same text must take the same time per character however long the answer is.
    #[test]
    fn a_large_answer_in_one_piece_is_split_quickly() {
        let text = "word ".repeat(200_000);
        let started = Instant::now();
        let (lines, _) = split_lines(&text, 80);
        assert_eq!(lines.len(), 12_499);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
