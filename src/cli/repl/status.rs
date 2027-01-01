//! `/status`: the session, its context window and its statistics.

use console::style;

use super::Repl;
use super::display::{heading, row};
use crate::cli::helpers::{count_omitted_turns, is_autonomous};
use crate::core::TelemetryManager;

const BAR_WIDTH: usize = 25;

impl Repl {
    pub fn print_status(&self) {
        let engine = &self.engine;
        heading("SESSION");
        row("Session", &engine.session.id);
        row("Model", engine.model.model_name());
        let memories = engine.memory.as_ref().map_or(0, |m| m.size());
        row("Memories", memories);
        row("Loaded skills", self.loaded_skills());
        row("Telemetry", telemetry());
        let mode = if is_autonomous() {
            "autonomous, nothing asks for approval"
        } else {
            "asks before changing something"
        };
        row("Mode", mode);

        let budget = &engine.context.budget;
        let used = self.context_use();
        let free = used
            .window
            .saturating_sub(used.total() + budget.response_headroom);
        heading("CONTEXT WINDOW BUDGET");
        let tokens = |n: usize| format!("{n} tokens");
        row("Window", tokens(used.window));
        row("System prompt", tokens(budget.system_prompt_tokens));
        row("Tool descriptions", tokens(budget.tool_descriptor_tokens));
        let count = engine.global_messages.len();
        let messages = format!("{} ({count} messages)", tokens(used.messages));
        row("Conversation", messages);
        row("Kept for the answer", tokens(budget.response_headroom));
        row("Free", tokens(free));
        row("Used", bar(used.percent()));
        let omitted = count_omitted_turns(&engine.global_messages);
        row("Turns left out", omitted);

        if let Some(metrics) = &engine.metrics {
            let compacted = metrics.turns().iter().filter(|t| t.compaction_fired);
            let summary = metrics.summary();
            let usage = summary.total_usage;
            heading("THIS SESSION SO FAR");
            row("Turns", summary.turn_count);
            row(
                "Successful",
                format!("{:.1}%", 100.0 - summary.error_rate * 100.0),
            );
            row("Retries after errors", summary.total_healer_retries);
            row("Compacted", format!("{} time(s)", compacted.count()));
            let (input, cached, output) = (usage.input, usage.cached, usage.output);
            row(
                "Tokens",
                format!("{input} in ({cached} cached), {output} out"),
            );
        }
    }

    fn loaded_skills(&self) -> String {
        let state = self
            .engine
            .dynamic_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut names: Vec<&str> = state.active_skills.iter().map(String::as_str).collect();
        names.sort_unstable();
        match names.len() {
            0 => "none".to_string(),
            _ => names.join(", "),
        }
    }
}

fn telemetry() -> &'static str {
    match TelemetryManager::global() {
        Some(telemetry) if telemetry.is_enabled() => "on, sent to Logfire",
        Some(telemetry) if telemetry.get_token().is_some() => "off (token saved)",
        _ => "off",
    }
}

fn bar(percent: f64) -> String {
    let filled = (percent / 100.0 * BAR_WIDTH as f64).round() as usize;
    let filled = filled.min(BAR_WIDTH);
    let full = style("█".repeat(filled));
    let full = match percent {
        p if p > 85.0 => full.red(),
        p if p > 70.0 => full.yellow(),
        _ => full.color256(150),
    };
    let rest = style("░".repeat(BAR_WIDTH - filled)).color256(239);
    format!("[{full}{rest}] {percent:.1}%")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_is_never_wider_than_its_frame() {
        for (percent, filled) in [(0.0, 0), (50.0, 13), (100.0, 25), (250.0, 25)] {
            let bar = bar(percent);
            let bar = console::strip_ansi_codes(&bar);
            assert_eq!(bar.matches('█').count(), filled, "{percent}");
            assert_eq!(bar.matches(['█', '░']).count(), BAR_WIDTH);
        }
    }
}
