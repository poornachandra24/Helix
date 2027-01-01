//! The list of commands, and suggestions while one is being typed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::display;
use crate::cli::editor::Suggestion;
use crate::config::{ApiFormat, AppConfig, Provider};
use crate::core::persistence;

struct Command {
    name: &'static str,
    /// Other names, suggested only once their first letter has been typed.
    aliases: &'static [&'static str],
    args: &'static str,
    meaning: &'static str,
}

const fn command(name: &'static str, args: &'static str, meaning: &'static str) -> Command {
    Command {
        name,
        aliases: &[],
        args,
        meaning,
    }
}

const COMMANDS: &[Command] = &[
    command("/help", "", "show this command guide"),
    command("/status", "", "show model, context use, memory and mode"),
    command("/clear", "", "start over with an empty conversation"),
    Command {
        aliases: &["/purge"],
        ..command(
            "/forget",
            "",
            "remove the last turn from history and memory",
        )
    },
    command(
        "/swarm",
        "<goal>",
        "split a large task among parallel agents",
    ),
    command("/verify", "", "run the project's tests now"),
    command(
        "/undo",
        "",
        "restore the files changed by the last turn (git only)",
    ),
    command(
        "/permissions",
        "[clear]",
        "show allow/deny rules, or drop approvals given this session",
    ),
    command("/config", "", "change provider, model and other settings"),
    command("/providers", "", "list configured API providers"),
    command("/use", "<name> [model]", "switch provider or model"),
    command("/sessions", "", "list previous sessions"),
    command("/resume", "<id>", "continue a previous session"),
    command(
        "/memory",
        "[query]",
        "search memories (--clear to delete them)",
    ),
    command(
        "/ontology",
        "[cmd]",
        "show or edit known facts (add, link, pin, forget)",
    ),
    command(
        "/thinking",
        "[level]",
        "show or set reasoning effort (low, medium, high, off or tokens)",
    ),
    command(
        "/auto",
        "[on|off|toggle]",
        "run tools without asking for approval",
    ),
    command("/mcp", "", "show MCP servers and their tools"),
    Command {
        aliases: &["/trace"],
        ..command("/telemetry", "[on|off]", "send traces to Logfire")
    },
    Command {
        aliases: &["/quit"],
        ..command("/exit", "", "end the session")
    },
];

pub fn print_help() {
    display::heading("COMMANDS");
    for c in COMMANDS {
        let names = [&[c.name], c.aliases].concat().join(" | ");
        display::entry(format!("{names} {}", c.args).trim_end(), c.meaning);
    }
}

/// Suggestions for what has been typed so far.
pub struct Completion {
    /// Models by provider, filled in the background.
    models: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

impl Completion {
    pub fn new(config: &AppConfig) -> Self {
        let models = Arc::<Mutex<HashMap<_, _>>>::default();
        let client = reqwest::Client::new();
        for provider in config.providers.clone() {
            let (client, models) = (client.clone(), models.clone());
            tokio::spawn(async move {
                let found = list_models(&client, &provider).await.unwrap_or_default();
                let mut models = models.lock().unwrap_or_else(|e| e.into_inner());
                models.insert(provider.name.to_lowercase(), found);
            });
        }
        Self { models }
    }

    pub fn suggest(&self, typed: &str, config: &AppConfig) -> Vec<Suggestion> {
        let (name, rest) = typed.split_once(char::is_whitespace).unwrap_or((typed, ""));
        let has_space = typed.len() > name.len();
        match name.to_lowercase().as_str() {
            "/use" if has_space => self.suggest_models(rest.trim_start(), config),
            "/resume" if has_space => suggest_sessions(rest.trim_start()),
            name => suggest_commands(name),
        }
    }

    fn suggest_models(&self, typed: &str, config: &AppConfig) -> Vec<Suggestion> {
        let (name, model) = split_provider(typed, config);
        let Some((name, model)) = name.zip(model) else {
            let typed = typed.to_lowercase();
            return provider_names(config)
                .filter(|name| name.to_lowercase().starts_with(&typed))
                .map(|name| (format!("/use {name}"), format!("switch to '{name}'")))
                .collect();
        };
        let mut models = vec![config.active_model.clone()];
        let known = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let of_provider = known.get(&name.to_lowercase()).into_iter().flatten();
        models.extend(of_provider.filter(|m| **m != config.active_model).cloned());
        let typed = model.to_lowercase();
        models
            .into_iter()
            .filter(|model| model.to_lowercase().starts_with(&typed))
            .map(|model| {
                let meaning = format!("use '{model}' on '{name}'");
                (format!("/use {name} {model}"), meaning)
            })
            .collect()
    }
}

/// Commands that start with `typed`, or all for a single `/`.
pub fn suggest_commands(typed: &str) -> Vec<Suggestion> {
    let suggestion = |name: &str, c: &Command| {
        let space = if c.args.is_empty() || c.name == "/permissions" {
            ""
        } else {
            " "
        };
        (format!("{name}{space}"), c.meaning.to_string())
    };
    COMMANDS
        .iter()
        .flat_map(|c| {
            let aliases = c.aliases.iter().filter(|_| typed.len() > 1);
            let names = std::iter::once(&c.name).chain(aliases);
            names
                .filter(|name| name.starts_with(typed))
                .map(move |name| suggestion(name, c))
        })
        .collect()
}

fn suggest_sessions(typed: &str) -> Vec<Suggestion> {
    persistence::list_sessions()
        .unwrap_or_default()
        .into_iter()
        .filter(|session| session.id.starts_with(typed))
        .take(5)
        .map(|session| {
            let time = session.modified_at.format("%Y-%m-%d %H:%M");
            (
                format!("/resume {}", session.id),
                format!("continue the session from {time}"),
            )
        })
        .collect()
}

fn provider_names(config: &AppConfig) -> impl Iterator<Item = &str> {
    let names = config.providers.iter().map(|p| p.name.as_str());
    names.chain(std::iter::once("auto"))
}

/// Split `<provider> [model]`. Names of providers can contain spaces, so the longest one that
/// fits counts. The model is `None` unless a space follows the provider.
pub fn split_provider<'a>(typed: &'a str, config: &AppConfig) -> (Option<String>, Option<&'a str>) {
    let found = provider_names(config)
        .filter_map(|name| {
            let start = typed.get(..name.len())?;
            let rest = &typed[name.len()..];
            let ends = rest.is_empty() || rest.starts_with(' ');
            (start.eq_ignore_ascii_case(name) && ends).then_some((name, rest))
        })
        .max_by_key(|(name, _)| name.len());
    match found {
        Some((name, rest)) => {
            let model = (!rest.is_empty()).then(|| rest.trim());
            (Some(name.to_string()), model)
        }
        None => (None, None),
    }
}

async fn list_models(client: &reqwest::Client, provider: &Provider) -> Option<Vec<String>> {
    let request = provider.list_models(client, Duration::from_secs(3));
    let response = request.send().await.ok()?.error_for_status().ok()?;
    let found: serde_json::Value = response.json().await.ok()?;
    let (list, name) = match provider.api_format {
        ApiFormat::OllamaNative => ("models", "name"),
        ApiFormat::OpenAiCompatible => ("data", "id"),
    };
    let mut models: Vec<String> = found[list]
        .as_array()?
        .iter()
        .filter_map(|model| Some(model[name].as_str()?.to_string()))
        .collect();
    models.sort();
    Some(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> AppConfig {
        let provider = |name: &str| Provider {
            name: name.to_string(),
            base_url: "http://localhost".to_string(),
            api_key: None,
            api_format: ApiFormat::OpenAiCompatible,
        };
        AppConfig {
            providers: ["Ollama", "Ollama (Local)", "Groq"].map(provider).to_vec(),
            active_provider: "Groq".to_string(),
            active_model: "small".to_string(),
            ..AppConfig::default()
        }
    }

    fn names(found: Vec<Suggestion>) -> Vec<String> {
        found.into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn commands_are_suggested_by_their_start() {
        assert_eq!(names(suggest_commands("/per")), ["/permissions"]);
        assert_eq!(names(suggest_commands("/us")), ["/use "]);
        assert_eq!(names(suggest_commands("/q")), ["/quit"]);
        assert_eq!(suggest_commands("/").len(), COMMANDS.len());
        assert!(suggest_commands("/nonsense").is_empty());
    }

    #[test]
    fn the_longest_provider_name_counts() {
        let split = |typed| split_provider(typed, &config());
        assert_eq!(split("groq"), (Some("Groq".into()), None));
        assert_eq!(split("GROQ big"), (Some("Groq".into()), Some("big")));
        assert_eq!(
            split("ollama (local) qwen3:8b"),
            (Some("Ollama (Local)".into()), Some("qwen3:8b"))
        );
        assert_eq!(split("auto"), (Some("auto".into()), None));
        assert_eq!(split("groqqy"), (None, None));
        assert_eq!(split("日本語"), (None, None));
        assert_eq!(split(""), (None, None));
    }

    #[test]
    fn providers_come_first_and_then_their_models() {
        let completion = Completion {
            models: Arc::default(),
        };
        let listed = vec!["big".to_string(), "small".to_string()];
        let known = HashMap::from([("groq".to_string(), listed)]);
        *completion.models.lock().unwrap() = known;
        let suggest = |typed| names(completion.suggest(typed, &config()));
        assert_eq!(suggest("/use ol"), ["/use Ollama", "/use Ollama (Local)"]);
        assert_eq!(suggest("/use groq "), ["/use Groq small", "/use Groq big"]);
        assert_eq!(suggest("/use groq b"), ["/use Groq big"]);
    }
}
