//! `/ontology`: facts about the user and the project that Helix keeps.

use anyhow::{Result, bail};
use console::style;
use rusqlite::Connection;

use super::Repl;
use super::display::{entry, fail, heading, note, ok};
use crate::memory::ontology;

impl Repl {
    pub fn ontology(&self, arg: &str) {
        let Some(memory) = &self.engine.memory else {
            return fail("Local memory/ontology store is not active.");
        };
        let workspace = self.workspace.to_string_lossy();
        let done = run(&memory.db, &workspace, &self.engine.session.id, arg);
        match done {
            Ok(Some(message)) => ok(&message),
            Ok(None) => {}
            Err(e) => fail(&format!("{e:#}")),
        }
    }
}

/// Run a subcommand. Returns what it did, or `None` if it has printed its output.
fn run(db: &Connection, workspace: &str, session: &str, arg: &str) -> Result<Option<String>> {
    let (command, rest) = arg.split_once(' ').unwrap_or((arg, ""));
    let rest = rest.trim();
    let done = match command.to_lowercase().as_str() {
        "" | "list" => {
            print(db, workspace)?;
            return Ok(None);
        }
        "add" => {
            let [kind, name, summary] = three(rest, "add <kind> <name> <summary>")?;
            ontology::upsert_entity(db, kind, name, summary, workspace, 100, "explicit", false)?;
            format!("Saved '{name}' ({kind}).")
        }
        "link" => {
            let [from, relation, to] = three(rest, "link <src> <relation> <dst>")?;
            let evidence = Some("User-defined via /ontology link");
            ontology::add_relation(
                db,
                from,
                relation,
                to,
                workspace,
                evidence,
                Some(session),
                true,
            )?;
            format!("Linked {from} —[{relation}]→ {to}.")
        }
        command @ ("pin" | "unpin" | "forget") => {
            if rest.is_empty() {
                bail!("Usage: /ontology {command} <name>");
            }
            let (found, done) = match command {
                "forget" => (ontology::forget_entity(db, rest, workspace)?, "Forgot"),
                "pin" => (ontology::set_pinned(db, rest, workspace, true)?, "pinned"),
                _ => (
                    ontology::set_pinned(db, rest, workspace, false)?,
                    "unpinned",
                ),
            };
            if !found {
                bail!("'{rest}' not found.");
            }
            match command {
                "forget" => format!("{done} '{rest}'."),
                _ => format!("'{rest}' {done}."),
            }
        }
        "clear" => {
            ontology::clear_all(db)?;
            "Cleared all entries and relations.".to_string()
        }
        _ => bail!("Unknown subcommand. Usage: /ontology [list|add|link|pin|unpin|forget|clear]"),
    };
    Ok(Some(done))
}

/// The first two words and the rest.
fn three<'a>(text: &'a str, usage: &str) -> Result<[&'a str; 3]> {
    let parts: Vec<&str> = text.splitn(3, ' ').map(str::trim).collect();
    match parts.try_into() {
        Ok(parts) => Ok(parts),
        Err(_) => bail!("Usage: /ontology {usage}"),
    }
}

fn print(db: &Connection, workspace: &str) -> Result<()> {
    heading("FACTS ABOUT YOU AND THIS WORKSPACE");
    let entities = ontology::list_entities(db, Some(workspace))?;
    if entities.is_empty() {
        note("No ontology entries yet.");
    }
    for e in entities {
        let pin = if e.pinned { " [PINNED]" } else { "" };
        println!(
            "  • [{}]{} {} — {} ({}%, {})",
            style(&e.kind).cyan(),
            style(pin).yellow().bold(),
            style(&e.name).bold(),
            e.summary,
            e.confidence_pct,
            e.source_type
        );
    }
    let relations = ontology::list_relations(db, workspace, false)?;
    if !relations.is_empty() {
        println!("\n  {}", style("Active Relations:").bold());
    }
    for r in relations {
        let relation = style(&r.relation).cyan();
        println!("  • {} —[{relation}]→ {}", r.src_name, r.dst_name);
    }
    println!("\n  Usage:");
    entry("/ontology add", "<kind> <name> <summary>");
    entry("/ontology link", "<src> <relation> <dst>");
    entry("/ontology pin | unpin | forget", "<name>");
    entry("/ontology clear", "");
    Ok(())
}
