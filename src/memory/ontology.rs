//! # Local User & Workspace Ontology (Semantic Knowledge Graph)
//!
//! Stores structured, inspectable, user-editable entities and relations directly
//! inside Helix's existing SQLite database (`memory_meta.db`):
//! - **`ontology_entities`**: facts, preferences, conventions, tools, projects, goals, decisions.
//! - **`ontology_relations`**: directed edges linking entities with provenance and superseding support.
//!
//! Explicit / pinned user rules always take precedence over inferred habits.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OntologyEntity {
    pub id: i64,
    pub kind: String,
    pub name: String,
    pub summary: String,
    pub scope: String,
    pub confidence_pct: u8,
    /// `"explicit"` (user-authored) or `"inferred"` (agent-extracted).
    pub source_type: String,
    pub pinned: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OntologyRelation {
    pub id: i64,
    pub src_name: String,
    pub relation: String,
    pub dst_name: String,
    pub evidence: Option<String>,
    pub source_session: Option<String>,
    pub superseded: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OntologyStats {
    pub entities: usize,
    pub active_relations: usize,
    pub pinned_entities: usize,
}

/// Initialize ontology tables in the shared SQLite connection.
pub fn init_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS ontology_entities (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            summary TEXT NOT NULL,
            scope TEXT NOT NULL DEFAULT 'global',
            confidence_pct INTEGER NOT NULL DEFAULT 80,
            source_type TEXT NOT NULL DEFAULT 'explicit',
            pinned INTEGER NOT NULL DEFAULT 0,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(name, scope)
        );
        CREATE TABLE IF NOT EXISTS ontology_relations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            src_id INTEGER NOT NULL REFERENCES ontology_entities(id) ON DELETE CASCADE,
            relation TEXT NOT NULL,
            dst_id INTEGER NOT NULL REFERENCES ontology_entities(id) ON DELETE CASCADE,
            evidence TEXT,
            source_session TEXT,
            valid_from TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            superseded_by INTEGER REFERENCES ontology_relations(id) ON DELETE SET NULL
        );
        CREATE INDEX IF NOT EXISTS idx_ontology_entities_scope ON ontology_entities(scope);
        CREATE INDEX IF NOT EXISTS idx_ontology_relations_src ON ontology_relations(src_id);",
    )
    .context("Failed to initialize ontology schema")?;
    // Enforce foreign key cascades for SQLite
    let _ = db.execute("PRAGMA foreign_keys = ON;", []);
    Ok(())
}

/// Insert or update an entity.
///
/// Explicit updates always overwrite inferred entries. An inferred update will never
/// overwrite an existing `pinned` or `explicit` entity.
#[allow(clippy::too_many_arguments)]
pub fn upsert_entity(
    db: &Connection,
    kind: &str,
    name: &str,
    summary: &str,
    scope: &str,
    confidence_pct: u8,
    source_type: &str,
    pinned: bool,
) -> Result<i64> {
    let kind = kind.trim();
    let name = name.trim();
    let summary = summary.trim();
    let scope = if scope.trim().is_empty() {
        "global"
    } else {
        scope.trim()
    };
    let source_type = if source_type == "inferred" {
        "inferred"
    } else {
        "explicit"
    };
    let confidence_pct = confidence_pct.min(100);

    if name.is_empty() {
        anyhow::bail!("Entity name cannot be empty");
    }

    let existing: Option<(i64, String, i64)> = db
        .query_row(
            "SELECT id, source_type, pinned FROM ontology_entities WHERE name = ?1 AND scope = ?2",
            params![name, scope],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();

    if let Some((id, existing_source, existing_pinned)) = existing {
        // Never allow inferred facts to overwrite explicit or pinned user rules
        if source_type == "inferred" && (existing_pinned != 0 || existing_source == "explicit") {
            return Ok(id);
        }
        let next_pinned = if pinned { 1 } else { existing_pinned };
        db.execute(
            "UPDATE ontology_entities
             SET kind = ?1, summary = ?2, confidence_pct = ?3, source_type = ?4,
                 pinned = ?5, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?6",
            params![
                kind,
                summary,
                confidence_pct as i64,
                source_type,
                next_pinned,
                id
            ],
        )?;
        Ok(id)
    } else {
        db.execute(
            "INSERT INTO ontology_entities (kind, name, summary, scope, confidence_pct, source_type, pinned)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                kind,
                name,
                summary,
                scope,
                confidence_pct as i64,
                source_type,
                if pinned { 1 } else { 0 }
            ],
        )?;
        Ok(db.last_insert_rowid())
    }
}

/// Add a directed relation `(src_name) -[relation]-> (dst_name)`.
///
/// Missing entities are auto-created as lightweight placeholder nodes.
/// When `supersede_existing` is `true`, any prior active relation with the same
/// `(src_id, relation)` is marked superseded by the newly created edge.
#[allow(clippy::too_many_arguments)]
pub fn add_relation(
    db: &Connection,
    src_name: &str,
    relation: &str,
    dst_name: &str,
    scope: &str,
    evidence: Option<&str>,
    source_session: Option<&str>,
    supersede_existing: bool,
) -> Result<i64> {
    let src_id = ensure_entity(db, src_name, scope)?;
    let dst_id = ensure_entity(db, dst_name, scope)?;
    let relation = relation.trim();
    if relation.is_empty() {
        anyhow::bail!("Relation name cannot be empty");
    }

    db.execute(
        "INSERT INTO ontology_relations (src_id, relation, dst_id, evidence, source_session)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![src_id, relation, dst_id, evidence, source_session],
    )?;
    let new_id = db.last_insert_rowid();

    if supersede_existing {
        db.execute(
            "UPDATE ontology_relations
             SET superseded_by = ?1
             WHERE src_id = ?2 AND relation = ?3 AND id != ?1 AND superseded_by IS NULL",
            params![new_id, src_id, relation],
        )?;
    }

    Ok(new_id)
}

fn ensure_entity(db: &Connection, name: &str, scope: &str) -> Result<i64> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("Entity name cannot be empty");
    }
    let scope = if scope.trim().is_empty() {
        "global"
    } else {
        scope.trim()
    };
    if let Ok(id) = db.query_row(
        "SELECT id FROM ontology_entities WHERE name = ?1 AND (scope = ?2 OR scope = 'global')
         ORDER BY CASE WHEN scope = ?2 THEN 0 ELSE 1 END LIMIT 1",
        params![name, scope],
        |r| r.get::<_, i64>(0),
    ) {
        return Ok(id);
    }
    upsert_entity(db, "entity", name, name, scope, 70, "explicit", false)
}

/// The entity that `name` means in a workspace: its own, or else the global one.
fn find_entity(db: &Connection, name: &str, workspace: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT id FROM ontology_entities WHERE name = ?1 AND scope IN (?2, 'global')
             ORDER BY scope = ?2 DESC LIMIT 1",
            params![name.trim(), workspace],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn set_pinned(db: &Connection, name: &str, workspace: &str, pinned: bool) -> Result<bool> {
    let Some(id) = find_entity(db, name, workspace)? else {
        return Ok(false);
    };
    db.execute(
        "UPDATE ontology_entities SET pinned = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
        params![pinned, id],
    )?;
    Ok(true)
}

pub fn forget_entity(db: &Connection, name: &str, workspace: &str) -> Result<bool> {
    let Some(id) = find_entity(db, name, workspace)? else {
        return Ok(false);
    };
    let _ = db.execute("PRAGMA foreign_keys = ON;", []);
    db.execute("DELETE FROM ontology_entities WHERE id = ?1", params![id])?;
    Ok(true)
}

pub fn clear_all(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM ontology_relations", [])?;
    db.execute("DELETE FROM ontology_entities", [])?;
    Ok(())
}

pub fn list_entities(db: &Connection, workspace_path: Option<&str>) -> Result<Vec<OntologyEntity>> {
    let sql = if workspace_path.is_some() {
        "SELECT id, kind, name, summary, scope, confidence_pct, source_type, pinned, updated_at
         FROM ontology_entities
         WHERE scope = 'global' OR scope = ?1
         ORDER BY pinned DESC, CASE WHEN source_type = 'explicit' THEN 0 ELSE 1 END, updated_at DESC"
    } else {
        "SELECT id, kind, name, summary, scope, confidence_pct, source_type, pinned, updated_at
         FROM ontology_entities
         ORDER BY pinned DESC, CASE WHEN source_type = 'explicit' THEN 0 ELSE 1 END, updated_at DESC"
    };

    let mut stmt = db.prepare(sql)?;
    let mapper = |r: &rusqlite::Row<'_>| {
        Ok(OntologyEntity {
            id: r.get(0)?,
            kind: r.get(1)?,
            name: r.get(2)?,
            summary: r.get(3)?,
            scope: r.get(4)?,
            confidence_pct: r.get::<_, i64>(5)?.clamp(0, 100) as u8,
            source_type: r.get(6)?,
            pinned: r.get::<_, i64>(7)? != 0,
            updated_at: r.get(8)?,
        })
    };

    let rows = if let Some(ws) = workspace_path {
        stmt.query_map(params![ws], mapper)?
    } else {
        stmt.query_map([], mapper)?
    };
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// Relations between entities that are visible in a workspace: its own and global ones.
pub fn list_relations(
    db: &Connection,
    workspace: &str,
    include_superseded: bool,
) -> Result<Vec<OntologyRelation>> {
    let mut stmt = db.prepare(
        "SELECT r.id, s.name, r.relation, d.name, r.evidence, r.source_session, r.superseded_by IS NOT NULL
         FROM ontology_relations r
         JOIN ontology_entities s ON s.id = r.src_id
         JOIN ontology_entities d ON d.id = r.dst_id
         WHERE s.scope IN (?1, 'global') AND d.scope IN (?1, 'global')
           AND (?2 OR r.superseded_by IS NULL)
         ORDER BY r.id DESC",
    )?;
    let rows = stmt.query_map(params![workspace, include_superseded], |r| {
        Ok(OntologyRelation {
            id: r.get(0)?,
            src_name: r.get(1)?,
            relation: r.get(2)?,
            dst_name: r.get(3)?,
            evidence: r.get(4)?,
            source_session: r.get(5)?,
            superseded: r.get::<_, i64>(6)? != 0,
        })
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

pub fn stats(db: &Connection) -> OntologyStats {
    let entities = db
        .query_row("SELECT COUNT(*) FROM ontology_entities", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0) as usize;
    let active_relations = db
        .query_row(
            "SELECT COUNT(*) FROM ontology_relations WHERE superseded_by IS NULL",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize;
    let pinned_entities = db
        .query_row(
            "SELECT COUNT(*) FROM ontology_entities WHERE pinned != 0",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize;
    OntologyStats {
        entities,
        active_relations,
        pinned_entities,
    }
}

/// Build a compact prompt context block containing pinned/explicit user ontology entries
/// and any keyword-relevant entities + active relations for the current workspace and query.
pub fn format_prompt_context(
    db: &Connection,
    workspace_path: &str,
    query: &str,
    max_entities: usize,
) -> String {
    let entities = match list_entities(db, Some(workspace_path)) {
        Ok(e) => e,
        Err(_) => return String::new(),
    };
    if entities.is_empty() {
        return String::new();
    }

    let query_lower = query.to_lowercase();
    let tokens: Vec<&str> = query_lower
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| t.len() >= 3)
        .collect();

    // Always keep pinned entities, then rank remaining by query term overlap + explicitness
    let mut scored: Vec<(i32, &OntologyEntity)> = entities
        .iter()
        .map(|e| {
            let mut score = if e.pinned { 100 } else { 0 };
            if e.source_type == "explicit" {
                score += 20;
            }
            if e.scope == workspace_path {
                score += 10;
            }
            let hay = format!("{} {} {}", e.name, e.kind, e.summary).to_lowercase();
            for tok in &tokens {
                if hay.contains(tok) {
                    score += 15;
                }
            }
            (score, e)
        })
        .collect();
    scored.sort_by_key(|scored| std::cmp::Reverse(scored.0));

    let relations = list_relations(db, workspace_path, false).unwrap_or_default();
    let active_rel_names: std::collections::HashSet<&str> = relations
        .iter()
        .flat_map(|r| [r.src_name.as_str(), r.dst_name.as_str()])
        .collect();

    let selected: Vec<&OntologyEntity> = scored
        .into_iter()
        .filter(|(s, e)| {
            // Skip auto-created placeholder nodes that no longer participate in any active relation
            if e.kind == "entity" && !e.pinned && !active_rel_names.contains(e.name.as_str()) {
                return false;
            }
            e.pinned || *s >= 30 || tokens.is_empty()
        })
        .take(max_entities)
        .map(|(_, e)| e)
        .collect();

    if selected.is_empty() {
        return String::new();
    }

    let mut out = String::from("\n\n### USER & WORKSPACE ONTOLOGY:\n");
    for e in &selected {
        let tag = if e.pinned { " [PINNED]" } else { "" };
        out.push_str(&format!(
            "- [{}]{} {}: {} ({}%, {})\n",
            e.kind, tag, e.name, e.summary, e.confidence_pct, e.source_type
        ));
    }

    if !relations.is_empty() {
        let names: std::collections::HashSet<&str> =
            selected.iter().map(|e| e.name.as_str()).collect();
        let relevant_rels: Vec<&OntologyRelation> = relations
            .iter()
            .filter(|r| names.contains(r.src_name.as_str()) || names.contains(r.dst_name.as_str()))
            .take(8)
            .collect();
        if !relevant_rels.is_empty() {
            out.push_str("Relations:\n");
            for r in relevant_rels {
                out.push_str(&format!(
                    "- {} —[{}]→ {}\n",
                    r.src_name, r.relation, r.dst_name
                ));
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        init_schema(&db).unwrap();
        db
    }

    #[test]
    fn test_explicit_and_pinned_precedence() {
        let db = setup();
        upsert_entity(
            &db,
            "user_preference",
            "git_workflow",
            "Always branch off main and open a PR",
            "global",
            100,
            "explicit",
            true,
        )
        .unwrap();

        // An inferred update must NOT overwrite an explicit/pinned rule
        upsert_entity(
            &db,
            "user_preference",
            "git_workflow",
            "Push directly to main",
            "global",
            95,
            "inferred",
            false,
        )
        .unwrap();

        let items = list_entities(&db, None).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].summary, "Always branch off main and open a PR");
        assert!(items[0].pinned);
        assert_eq!(items[0].source_type, "explicit");
    }

    #[test]
    fn test_superseding_relations_and_prompt_context() {
        let db = setup();
        upsert_entity(
            &db,
            "project",
            "Helix",
            "Rust autonomous coding agent CLI",
            "/repo/helix",
            100,
            "explicit",
            true,
        )
        .unwrap();
        add_relation(
            &db,
            "Helix",
            "uses_memory",
            "ruvector-sona",
            "/repo/helix",
            None,
            Some("s1"),
            true,
        )
        .unwrap();
        add_relation(
            &db,
            "Helix",
            "uses_memory",
            "local-ontology",
            "/repo/helix",
            Some("Replaced ruvector-sona"),
            Some("s2"),
            true,
        )
        .unwrap();

        let active = list_relations(&db, "/repo/helix", false).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].dst_name, "local-ontology");

        let all = list_relations(&db, "/repo/helix", true).unwrap();
        assert_eq!(all.len(), 2);

        let block = format_prompt_context(&db, "/repo/helix", "how does Helix store memory", 5);
        assert!(block.contains("Helix"));
        assert!(block.contains("[PINNED]"));
        assert!(block.contains("local-ontology"));
        assert!(!block.contains("ruvector-sona"));
    }

    #[test]
    fn test_pin_forget_and_stats() {
        let db = setup();
        upsert_entity(
            &db,
            "tool",
            "cargo",
            "Rust build tool",
            "global",
            90,
            "explicit",
            false,
        )
        .unwrap();
        assert_eq!(stats(&db).entities, 1);
        assert_eq!(stats(&db).pinned_entities, 0);

        assert!(set_pinned(&db, "cargo", "/repo", true).unwrap());
        assert_eq!(stats(&db).pinned_entities, 1);

        assert!(forget_entity(&db, "cargo", "/repo").unwrap());
        assert_eq!(stats(&db).entities, 0);
    }

    #[test]
    fn projects_do_not_see_or_change_each_others_facts() {
        let db = setup();
        let link = |from: &str, to: &str, workspace: &str| {
            add_relation(&db, from, "uses", to, workspace, None, None, true).unwrap();
        };
        link("ClientA", "SecretVendor", "/a");
        link("api", "x", "/a");
        link("api", "y", "/b");

        for query in ["api", "anything else", ""] {
            let block = format_prompt_context(&db, "/b", query, 8);
            assert!(!block.contains("SecretVendor"), "{block}");
        }
        assert!(format_prompt_context(&db, "/c", "", 8).is_empty());
        assert_eq!(list_relations(&db, "/b", false).unwrap().len(), 1);

        assert!(set_pinned(&db, "api", "/b", true).unwrap());
        assert_eq!(stats(&db).pinned_entities, 1);
        assert!(forget_entity(&db, "api", "/b").unwrap());
        assert!(!forget_entity(&db, "api", "/b").unwrap());
        assert_eq!(list_relations(&db, "/a", false).unwrap().len(), 2);
    }
}
