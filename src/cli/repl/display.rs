//! Boxes, headings and other fixed output.

use console::{StyledObject, style};
use unicode_width::UnicodeWidthStr;

use crate::cli::helpers::wrap_text;
use crate::core::context;

#[derive(Clone, Copy, PartialEq)]
pub enum Speaker {
    User,
    Helix,
}

impl Speaker {
    fn paint(self, text: impl ToString) -> StyledObject<String> {
        match self {
            Self::User => style(text.to_string()).blue(),
            Self::Helix => style(text.to_string()).yellow(),
        }
    }

    pub fn box_top(self, width: usize) -> String {
        let name = match self {
            Self::User => "You",
            Self::Helix => "Helix",
        };
        let line = "─".repeat(width.saturating_sub(name.len()));
        format!(
            "  {}{}{}",
            self.paint("╭── "),
            self.paint(name).bold(),
            self.paint(format!(" {line}╮"))
        )
    }

    pub fn box_line(self, text: &str, width: usize) -> String {
        let text = text.replace('\t', "    ");
        let shown = console::strip_ansi_codes(&text).width();
        let padding = " ".repeat(width.saturating_sub(shown));
        let side = self.paint("│");
        format!("  {side}  {text}{padding}  {side}")
    }

    /// The start of a line that is still being written.
    pub fn open_line(self, text: &str) -> String {
        format!("  {}  {text}", self.paint("│"))
    }

    pub fn box_bottom(self, label: &str, width: usize) -> String {
        let free = (width + 4).saturating_sub(label.width());
        let left = free / 2;
        format!(
            "  {}{}{}",
            self.paint(format!("╰{}", "─".repeat(left))),
            self.paint(label).bold(),
            self.paint(format!("{}╯", "─".repeat(free - left)))
        )
    }
}

/// Width of the text in a box. Asked each time because the terminal can be resized.
pub fn content_width() -> usize {
    let columns = console::Term::stdout()
        .size_checked()
        .map_or(80, |(_, columns)| columns as usize);
    columns.saturating_sub(8).max(40)
}

fn boxed<'a>(speaker: Speaker, lines: impl Iterator<Item = &'a str>, label: &str, width: usize) {
    println!("{}", speaker.box_top(width));
    for line in lines {
        println!("{}", speaker.box_line(line, width));
    }
    println!("{}", speaker.box_bottom(label, width));
}

pub fn message(speaker: Speaker, text: &str) {
    let width = content_width();
    let lines = wrap_text(text.trim(), width);
    boxed(speaker, lines.iter().map(String::as_str), "", width);
}

pub fn answer(markdown: &str, label: &str, width: usize) {
    let skin = termimad::MadSkin::default();
    let text = termimad::FmtText::from_text(&skin, markdown.into(), Some(width)).to_string();
    boxed(Speaker::Helix, text.lines(), label, width);
}

/// Show a resumed conversation: what was said, without tool traffic.
pub fn history(messages: &[serde_json::Value]) {
    for entry in messages {
        let shown = match entry["role"].as_str() {
            Some("user") => context::user_input(entry).map(|text| (Speaker::User, text)),
            Some("assistant") => entry["content"].as_str().map(|text| (Speaker::Helix, text)),
            _ => None,
        };
        if let Some((speaker, text)) = shown
            && !text.trim().is_empty()
        {
            println!();
            message(speaker, text);
        }
    }
}

pub fn heading(title: &str) {
    println!("\n  {}", style(title).bold().cyan());
    println!("  {}", style("─".repeat(50)).color256(240));
}

pub fn row(name: &str, value: impl std::fmt::Display) {
    println!("  {:20}: {value}", style(name).color256(244));
}

/// One line of a list of commands or choices.
pub fn entry(name: &str, meaning: &str) {
    println!("    {:30}  {meaning}", style(name).cyan());
}

pub fn ok(text: &str) {
    println!("  {}", style(format!("✔ {text}")).green());
}

pub fn fail(text: &str) {
    println!("  {}", style(format!("✘ {text}")).red());
}

pub fn note(text: &str) {
    println!("  {}", style(text).dim());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_part_of_a_box_is_equally_wide() {
        let width = |line: String| console::strip_ansi_codes(&line).width();
        for speaker in [Speaker::User, Speaker::Helix] {
            let expected = width(speaker.box_top(50));
            for text in ["", "plain", "日本語 é", "a\tb", "\x1b[1mbold\x1b[0m"] {
                assert_eq!(width(speaker.box_line(text, 50)), expected, "{text:?}");
            }
            for label in ["", " 1.2s ", " 12.34s "] {
                assert_eq!(width(speaker.box_bottom(label, 50)), expected);
            }
        }
    }
}
