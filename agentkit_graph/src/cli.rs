//! `agentkit graph …` — der Zugang des MENSCHEN zum Graphen.
//!
//! Die Tools (`crate::tools`) sind die Sicht des Modells; was hier steht, darf
//! das Modell gerade nicht: Wissen auf die Benutzer-Ebene heben. Die
//! Executable reicht nur durch — Verzeichnisse, wer der Mensch ist und wie man
//! ihn fragt. Dadurch ist das Verb ohne Terminal testbar.

use std::collections::{BTreeSet, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use crate::access::GraphAccess;
use crate::error::GraphError;
use crate::federation::{GraphFederation, USER_PREFIX};
use crate::model::{Actor, ClaimStatus, GraphClaim, GraphLayer, GraphRevision};
use crate::store::{GraphIndex, GraphOp, GraphStore};

pub const HELP: &str = "\
agentkit graph — den Wissensgraphen als Mensch ansehen und pflegen

Aufruf:
  agentkit graph status              Stand: Aussagen je Ebene, Ort, bestätigt?
  agentkit graph list [--user] [--all]
                                     Dauerhafte Aussagen des Projekts (--user:
                                     des Benutzer-Wissens; --all: auch
                                     Vorläufiges, Ersetztes, Zurückgezogenes)
  agentkit graph show <ID>           Eine Aussage mit ihren Quellen
  agentkit graph forget <ID> [--dry-run]
                                     Delete a claim (C-…) PERMANENTLY, or an
                                     entity (E-…) with every claim about it.
                                     Lists what goes first; --dry-run only
                                     lists it and changes nothing.
  agentkit graph merge <VON> <NACH>  Entity VON in Entity NACH zusammenführen
  agentkit graph rename <ID> <NAME>  Entity umbenennen (alter Name bleibt Alias)
  agentkit graph doctor [--repair]   Check the bundles for inconsistencies and
                                     list every unreadable document. --repair
                                     renames those to <name>.md.broken (asks
                                     first; nothing is deleted).
  agentkit graph trust               Das Projekt-Bundle als eigenes bestätigen
                                     (für ein geklontes Repository mit Graph)
  agentkit graph promote --user <ID> Bestätigte Aussage des Projekts ins
                                     Benutzer-Wissen heben. Sie ist danach in
                                     JEDEM Projekt sichtbar.

IDs with the prefix u: (u:C-17, u:E-3) mean the user knowledge, all others the
project. forget (except with --dry-run), merge, rename, promote and
doctor --repair ask first and therefore run only at a terminal.

Optionen:
  --graph DIR          Projekt-Bundle (Standard: <workspace>/.agentkit/graph)
  -w, --workspace DIR  Workspace, zu dem das Projekt-Bundle gehört (Standard: .)
  -h, --help           Diese Hilfe";

/// Was die Executable dem Verb mitgibt.
pub struct GraphCli<'a> {
    pub project_dir: PathBuf,
    /// `None`, wenn es kein Konfigurationsverzeichnis gibt.
    pub user_dir: Option<PathBuf>,
    /// Wer am Terminal sitzt — steht als Freigebender an der Aussage.
    pub human: Actor,
    /// Schlüssel des Benutzers für [`crate::trust`]; `None` ohne
    /// Konfigurationsverzeichnis.
    pub owner_key: Option<String>,
    /// Stellt dem Menschen eine Ja/Nein-Frage. Muss `false` liefern, wenn
    /// niemand da ist, der antworten kann (kein Terminal): eine Freigabe, die
    /// ein Skript — oder ein Agent über seine Shell — sich selbst erteilt, ist
    /// keine.
    pub confirm: &'a mut dyn FnMut(&str) -> bool,
}

/// Führt ein Unterkommando aus; die Ausgabe geht nach `out`.
pub fn dispatch(args: &[String], cli: &mut GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["status"] => status(cli, out),
        ["list", flags @ ..] if flags.iter().all(|f| matches!(*f, "--user" | "--all")) => list(
            cli,
            flags.contains(&"--user"),
            flags.contains(&"--all"),
            out,
        ),
        ["show", id] => show(id, cli, out),
        ["forget", id] => forget(id, false, cli, out),
        ["forget", id, "--dry-run"] | ["forget", "--dry-run", id] => forget(id, true, cli, out),
        ["merge", from, into] => merge(from, into, cli, out),
        ["rename", id, name @ ..] if !name.is_empty() => rename(id, &name.join(" "), cli, out),
        ["doctor"] => doctor(cli, false, out),
        ["doctor", "--repair"] => doctor(cli, true, out),
        ["trust"] => trust(cli, out),
        ["promote", "--user", id] => promote_to_user(id, cli, out),
        [] => Err(format!("Unterkommando fehlt.\n\n{HELP}")),
        [known @ ("status" | "list" | "show" | "forget" | "merge" | "rename" | "doctor"
        | "trust" | "promote"), ..] => Err(format!("falsche Argumente für '{known}'.\n\n{HELP}")),
        [other, ..] => Err(format!("unbekanntes Unterkommando '{other}'.\n\n{HELP}")),
    }
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

/// The message of an error from the graph. It may quote text from a document,
/// so it is escaped like every other graph text.
fn graph_error(e: GraphError) -> String {
    escape_controls(&e.to_string())
}

/// Prints one line that may contain text from the graph. That text may come
/// from a model or an imported document, so it is shown escaped.
fn print_line(out: &mut dyn Write, line: &str) -> Result<(), String> {
    writeln!(out, "{}", escape_controls(line)).map_err(io)
}

/// The error for an ID that nothing in the graph has.
fn missing(kind: &str, id: &str) -> String {
    escape_controls(&format!("no {kind} '{}'", id.trim()))
}

fn user_dir<'a>(cli: &'a GraphCli) -> Result<&'a PathBuf, String> {
    cli.user_dir.as_ref().ok_or_else(|| {
        "kein Konfigurationsverzeichnis — es gibt keinen Ort für das Benutzer-Wissen".to_string()
    })
}

/// Der Store, den eine ID meint: mit `u:` das Benutzer-Bundle, sonst das
/// Projekt. Schreibend geöffnet, aber ohne ein fehlendes Bundle anzulegen.
fn store_for<'a>(cli: &GraphCli, id: &'a str) -> Result<(GraphStore, &'a str), String> {
    let id = id.trim();
    let (dir, local) = match id.strip_prefix(USER_PREFIX) {
        Some(local) => (user_dir(cli)?, local),
        None => (&cli.project_dir, id),
    };
    let store = GraphStore::open_lazy(dir).map_err(graph_error)?;
    Ok((store, local))
}

fn prefix_of(id: &str) -> &'static str {
    if id.trim().starts_with(USER_PREFIX) {
        USER_PREFIX
    } else {
        ""
    }
}

fn claim_line(index: &GraphIndex, claim: &GraphClaim, prefix: &str) -> String {
    let name = |id: &str| {
        index
            .entity(id)
            .map_or_else(|| id.to_string(), |e| e.canonical_name.clone())
    };
    format!(
        "[{prefix}{}] ({}) --[{}]--> ({})  {} · {:.2} · {}@{}",
        claim.id,
        name(&claim.subject),
        claim.predicate,
        name(&claim.object),
        claim.status,
        claim.confidence,
        claim.layer,
        claim.scope
    )
}

/// Eine Aussage zählt als Wissen, wenn sie dauerhaft ist und weder ersetzt
/// noch zurückgezogen.
fn is_knowledge(claim: &GraphClaim) -> bool {
    claim.layer == GraphLayer::Canonical && claim.status == ClaimStatus::Confirmed
}

fn status(cli: &GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let project = GraphStore::open_read_only(&cli.project_dir).map_err(graph_error)?;
    let durable = project.claims().filter(|c| is_knowledge(c)).count();
    let working = project
        .claims()
        .filter(|c| c.layer == GraphLayer::Working)
        .count();
    let confirmed = match &cli.owner_key {
        _ if !cli.project_dir.join(crate::BUNDLE_INDEX).exists() => "noch nicht angelegt",
        Some(key) if crate::trust::is_signed(&cli.project_dir, key) => "bestätigt",
        _ => "NICHT bestätigt (agentkit graph trust)",
    };
    writeln!(
        out,
        "Projekt:  {} — {durable} Aussagen dauerhaft, {working} vorläufig, {} insgesamt ({confirmed})",
        cli.project_dir.display(),
        project.claim_count()
    )
    .map_err(io)?;
    match &cli.user_dir {
        Some(dir) => {
            let user = GraphStore::open_read_only(dir).map_err(graph_error)?;
            writeln!(
                out,
                "Benutzer: {} — {} Aussagen",
                dir.display(),
                user.claims().filter(|c| is_knowledge(c)).count()
            )
        }
        None => writeln!(out, "Benutzer: kein Konfigurationsverzeichnis"),
    }
    .map_err(io)
}

fn list(cli: &GraphCli, user: bool, all: bool, out: &mut dyn Write) -> Result<(), String> {
    let (dir, prefix) = if user {
        (user_dir(cli)?, USER_PREFIX)
    } else {
        (&cli.project_dir, "")
    };
    let index = GraphStore::open_read_only(dir).map_err(graph_error)?;
    let mut shown = 0;
    for claim in index.claims().filter(|c| all || is_knowledge(c)) {
        print_line(out, &claim_line(&index, claim, prefix))?;
        shown += 1;
    }
    if shown == 0 {
        writeln!(out, "(keine Aussagen)").map_err(io)?;
    }
    Ok(())
}

fn show(id: &str, cli: &GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let (store, local) = store_for(cli, id)?;
    let index = store.snapshot();
    let claim = index.claim(local).ok_or_else(|| missing("claim", id))?;
    let prefix = prefix_of(id);
    print_line(out, &claim_line(&index, claim, prefix))?;
    print_line(out, &format!("  created by {}", claim.created_by))?;
    if let Some(from) = &claim.promoted_from {
        print_line(out, &format!("  promoted from {from}"))?;
    }
    for v in &claim.verified {
        print_line(out, &format!("  bestätigt von {}", v.by))?;
    }
    if let Some(newer) = &claim.superseded_by {
        print_line(out, &format!("  superseded by {prefix}{newer}"))?;
    }
    if let Some(r) = &claim.retracted {
        print_line(out, &format!("  retracted by {}: {}", r.by, r.reason))?;
    }
    for source in claim.source_ids.iter().filter_map(|s| index.source(s)) {
        print_line(
            out,
            &format!(
                "  Source {prefix}{} ({}{}): {}",
                source.id,
                source.source_type,
                source
                    .tool_call_id
                    .as_deref()
                    .map(|c| format!(", {c}"))
                    .unwrap_or_default(),
                source.excerpt.as_deref().unwrap_or("—")
            ),
        )?;
    }
    Ok(())
}

fn ask(cli: &mut GraphCli, frage: &str) -> Result<(), String> {
    if (cli.confirm)(frage) {
        Ok(())
    } else {
        Err("nicht bestätigt — nichts geändert".to_string())
    }
}

/// Deletes a claim, or an entity with its claims. The listing comes from the
/// same edit that runs afterwards, so it names exactly what goes. Under the
/// write lock the edit runs again on the current state; when that would delete
/// anything else than the listing showed (the graph changed while the question
/// was open), nothing is deleted.
fn forget(id: &str, dry_run: bool, cli: &mut GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let (store, local) = store_for(cli, id)?;
    let index = store.snapshot();
    let is_claim = index.claim(local).is_some();
    if !is_claim && index.entity(local).is_none() {
        return Err(missing("claim or entity", id));
    }
    let edit = |index: &GraphIndex, revision: GraphRevision| {
        if is_claim {
            crate::maintain::forget_claim(index, local, revision)
        } else {
            crate::maintain::forget_entity(index, local, revision)
        }
    };
    let after = edit(&index, index.revision()).map_err(graph_error)?;
    let approved = Removal::between(&index, &after);
    let listing = approved.listing(&index, prefix_of(id));
    if dry_run {
        return writeln!(out, "Would delete (dry run, nothing changed):\n{listing}").map_err(io);
    }
    ask(
        cli,
        &format!(
            "{listing}\nDelete these records PERMANENTLY? (Retracting a claim with a reason would keep it as evidence.)"
        ),
    )?;
    store
        .rewrite(|current, revision| {
            let next = edit(current, revision)?;
            if Removal::between(current, &next) != approved {
                return Err(GraphError::Invalid(
                    "the graph changed after the listing, so it no longer shows what would go; \
                     nothing deleted, run forget again"
                        .to_string(),
                ));
            }
            Ok(next)
        })
        .map_err(graph_error)?;
    print_line(out, &format!("Deleted: {}.", id.trim()))
}

/// The IDs of the records that an edit removes from an index.
#[derive(PartialEq, Eq)]
struct Removal {
    claims: BTreeSet<String>,
    entities: BTreeSet<String>,
    sources: BTreeSet<String>,
}

impl Removal {
    /// What `index` contains and `after` no longer does.
    fn between(index: &GraphIndex, after: &[GraphOp]) -> Self {
        let mut kept = HashSet::new();
        for op in after {
            match op {
                GraphOp::Claim(c) => kept.insert(("C", c.id.as_str())),
                GraphOp::Entity(e) => kept.insert(("E", e.id.as_str())),
                GraphOp::Source(s) => kept.insert(("S", s.id.as_str())),
                _ => false,
            };
        }
        let gone = |kind: &'static str, ids: &mut dyn Iterator<Item = &String>| {
            ids.filter(|id| !kept.contains(&(kind, id.as_str())))
                .cloned()
                .collect::<BTreeSet<String>>()
        };
        Removal {
            claims: gone("C", &mut index.claims().map(|c| &c.id)),
            entities: gone("E", &mut index.entities().map(|e| &e.id)),
            sources: gone("S", &mut index.sources().map(|s| &s.id)),
        }
    }

    /// One line per record, grouped by kind. Text from the graph may come from
    /// a model, so control characters are shown escaped: they must not be able
    /// to rewrite or hide lines of the question.
    fn listing(&self, index: &GraphIndex, prefix: &str) -> String {
        let claims: Vec<String> = index
            .claims()
            .filter(|c| self.claims.contains(&c.id))
            .map(|c| claim_line(index, c, prefix))
            .collect();
        let entities: Vec<String> = index
            .entities()
            .filter(|e| self.entities.contains(&e.id))
            .map(|e| {
                format!(
                    "[{prefix}{}] {} ({}, {}@{})",
                    e.id, e.canonical_name, e.entity_type, e.layer, e.scope
                )
            })
            .collect();
        let sources: Vec<String> = index
            .sources()
            .filter(|s| self.sources.contains(&s.id))
            .map(|s| format!("[{prefix}{}] {}", s.id, s.source_type))
            .collect();
        let mut text = String::new();
        for (title, lines) in [
            ("Claims", claims),
            ("Entities", entities),
            ("Sources", sources),
        ] {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("{title} ({}):", lines.len()));
            for line in lines {
                text.push_str("\n  ");
                text.push_str(&escape_controls(&line));
            }
        }
        text
    }
}

/// `text` with control characters, bidirectional controls and the Unicode line
/// and paragraph separators escaped (`\u{1b}`), so a terminal shows them
/// instead of acting on them.
fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control()
            || matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
        {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

fn merge(from: &str, into: &str, cli: &mut GraphCli, out: &mut dyn Write) -> Result<(), String> {
    if prefix_of(from) != prefix_of(into) {
        return Err("both entities must be in the same bundle".to_string());
    }
    let (store, from_local) = store_for(cli, from)?;
    let into_local = into.trim().trim_start_matches(USER_PREFIX);
    let index = store.snapshot();
    let name = |id: &str| {
        index
            .entity(id)
            .map(|e| e.canonical_name.clone())
            .ok_or_else(|| missing("entity", id))
    };
    let question = format!(
        "Merge '{}' ({}) into '{}' ({})? All claims about the first then apply to the second.",
        name(from_local)?,
        from.trim(),
        name(into_local)?,
        into.trim()
    );
    ask(cli, &escape_controls(&question))?;
    store
        .rewrite(|index, revision| {
            crate::maintain::merge_entities(index, from_local, into_local, revision)
        })
        .map_err(graph_error)?;
    print_line(out, &format!("Merged: {} → {}.", from.trim(), into.trim()))
}

fn rename(id: &str, name: &str, cli: &mut GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let (store, local) = store_for(cli, id)?;
    let old = store
        .snapshot()
        .entity(local)
        .map(|e| e.canonical_name.clone())
        .ok_or_else(|| missing("entity", id))?;
    ask(
        cli,
        &escape_controls(&format!("Rename '{old}' ({}) to '{name}'?", id.trim())),
    )?;
    store
        .rewrite(|index, revision| crate::maintain::rename_entity(index, local, name, revision))
        .map_err(graph_error)?;
    print_line(out, &format!("Renamed: '{old}' → '{name}'."))
}

/// Bestätigt das Projekt-Bundle als eigenes — der ausdrückliche Weg für alle,
/// die nie interaktiv starten. Ohne Rückfrage: das Kommando IST die Antwort.
fn trust(cli: &GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let key = cli
        .owner_key
        .as_deref()
        .ok_or("kein Konfigurationsverzeichnis — dort läge der Schlüssel")?;
    if !cli.project_dir.join(crate::BUNDLE_INDEX).exists() {
        return Err(format!(
            "in {} liegt kein Graph-Bundle",
            cli.project_dir.display()
        ));
    }
    crate::trust::sign(&cli.project_dir, key).map_err(graph_error)?;
    writeln!(
        out,
        "Bestätigt: {} wird künftig gelesen.",
        cli.project_dir.display()
    )
    .map_err(io)
}

/// Check the bundle without writing to it.
fn findings(dir: &std::path::Path, label: &str) -> Vec<String> {
    let index = match GraphStore::open_read_only(dir) {
        Ok(index) => index,
        // `load` stops at the first bad document; list all of them so one
        // repair round is enough.
        Err(e) => {
            let broken = crate::okf::bundle::broken_documents(dir).unwrap_or_default();
            if broken.is_empty() {
                return vec![format!("{label}: cannot read bundle — {e}")];
            }
            return broken
                .iter()
                .map(|(_, e)| format!("{label}: cannot read bundle — {e}"))
                .collect();
        }
    };
    let mut out = Vec::new();
    for claim in index.claims() {
        for endpoint in [&claim.subject, &claim.object] {
            if index.entity(endpoint).is_none() {
                out.push(format!(
                    "{label}: {} references missing entity {endpoint}",
                    claim.id
                ));
            }
        }
        for source in &claim.source_ids {
            if index.source(source).is_none() {
                out.push(format!(
                    "{label}: {} references missing source {source}",
                    claim.id
                ));
            }
        }
        if let Some(newer) = claim
            .superseded_by
            .as_ref()
            .filter(|n| index.claim(n).is_none())
        {
            out.push(format!(
                "{label}: {} is superseded by missing claim {newer}",
                claim.id
            ));
        }
        if (claim.status == ClaimStatus::Retracted) != claim.retracted.is_some() {
            out.push(format!(
                "{label}: {} — status and retraction record disagree",
                claim.id
            ));
        }
    }
    if let Err(e) = inspect_bundle_files(dir, label, &mut out) {
        out.push(format!("{label}: cannot inspect {}: {e}", dir.display()));
    }
    out
}

/// Report interrupted commits and graph data hidden from read-only clients
/// by a missing root index. Empty layers and nested indexes are harmless.
fn inspect_bundle_files(
    dir: &std::path::Path,
    label: &str,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if kind.is_dir() {
                pending.push(path);
            } else if (name.starts_with("graph.lock") && name != crate::store::OS_LOCK_FILE)
                || name.contains(".tmp-")
            {
                out.push(format!(
                    "{label}: {} remains from a running or interrupted commit",
                    path.display()
                ));
            }
        }
    }

    // The store skips OKF when the root index is missing. Ask the reader
    // directly so unrelated Markdown does not count as graph data.
    let index = dir.join(crate::BUNDLE_INDEX);
    if !index.try_exists()? {
        let records = crate::okf::bundle::load(dir).map_err(std::io::Error::other)?;
        if !records.is_empty() {
            out.push(format!(
                "{label}: found graph records but {} is missing",
                index.display()
            ));
        }
    }
    Ok(())
}

/// Quarantines the unreadable documents of both bundles after one question
/// that names them all.
fn quarantine(cli: &mut GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let mut bundles = vec![("Projekt", cli.project_dir.clone())];
    bundles.extend(cli.user_dir.clone().map(|dir| ("Benutzer", dir)));
    let mut broken = Vec::new();
    let mut repairs = Vec::new();
    for (label, dir) in &bundles {
        // Same rule as `GraphStore::quarantine_broken_documents`: without an
        // index the directory is not a bundle, so nothing is named or moved.
        if !dir.join(crate::BUNDLE_INDEX).exists() {
            continue;
        }
        let documents = crate::okf::bundle::broken_documents(dir).map_err(graph_error)?;
        let mut paths = std::collections::BTreeSet::new();
        for (path, _) in documents {
            broken.push(escape_controls(&format!("{label}: {}", path.display())));
            paths.insert(path);
        }
        if !paths.is_empty() {
            repairs.push((dir, paths));
        }
    }
    if broken.is_empty() {
        return writeln!(out, "No unreadable documents.").map_err(io);
    }
    ask(
        cli,
        &format!(
            "Rename these unreadable documents to <name>.md.broken? Their entities and \
             claims leave the graph until the files are restored.\n{}",
            broken.join("\n")
        ),
    )?;
    for (dir, paths) in repairs {
        let moved = GraphStore::quarantine_broken_documents(dir, &paths);
        for moved in moved.map_err(graph_error)? {
            print_line(out, &format!("Quarantined: {}", moved.display()))?;
        }
    }
    Ok(())
}

fn doctor(cli: &mut GraphCli, repair: bool, out: &mut dyn Write) -> Result<(), String> {
    if repair {
        quarantine(cli, out)?;
    }
    let mut all = findings(&cli.project_dir, "Projekt");
    if let Some(dir) = &cli.user_dir {
        all.extend(findings(dir, "Benutzer"));
    }
    if all.is_empty() {
        return writeln!(out, "Keine Auffälligkeiten.").map_err(io);
    }
    for line in &all {
        print_line(out, line)?;
    }
    Err(format!("{} Auffälligkeit(en)", all.len()))
}

/// Projekt-Bundle lesend, Benutzer-Bundle so, dass es beim ersten Schreiben
/// entsteht.
fn open(cli: &GraphCli) -> Result<GraphFederation, String> {
    let project = GraphStore::open_frozen(&cli.project_dir).map_err(graph_error)?;
    let legacy = project.snapshot().workspace_scopes();
    let access = GraphAccess::project(cli.human.as_str(), "cli", &legacy);
    let access = GraphAccess::read_only(cli.human.as_str(), access.view.without_working());
    let fed = GraphFederation::single(Arc::new(project), access);
    let user = GraphStore::open_lazy(user_dir(cli)?).map_err(graph_error)?;
    Ok(fed.with_user(Arc::new(user)))
}

fn promote_to_user(id: &str, cli: &mut GraphCli, out: &mut dyn Write) -> Result<(), String> {
    let fed = open(cli)?;
    let (export, _) = fed
        .evidence(id)
        .filter(|_| !id.trim().starts_with(USER_PREFIX))
        .ok_or_else(|| {
            missing(
                &format!(
                    "claim in the project knowledge of {}:",
                    cli.project_dir.display()
                ),
                id,
            )
        })?;

    // The human sees WHAT they approve, including the evidence that goes along.
    // Escaped per field: the line breaks of the question itself are real.
    let mut question = format!(
        "({}) --[{}]--> ({})\n  Status: {} | Confidence: {:.2}\n",
        escape_controls(&export.subject.canonical_name),
        escape_controls(&export.claim.predicate),
        escape_controls(&export.object.canonical_name),
        export.claim.status,
        export.claim.confidence
    );
    for source in export.sources.iter().filter(|s| s.is_foreign()) {
        question.push_str(&format!(
            "  Source {} ({}): {}\n",
            escape_controls(&source.id),
            escape_controls(&source.source_type),
            escape_controls(source.excerpt.as_deref().unwrap_or("—"))
        ));
    }
    question
        .push_str("Copy this claim into the user knowledge? It is then visible in EVERY project.");
    if !(cli.confirm)(&question) {
        return Err("not approved, nothing changed".to_string());
    }

    let receipt = fed
        .promote_to_user(id, cli.human.clone())
        .map_err(graph_error)?;
    print_line(
        out,
        &format!(
            "Copied as {USER_PREFIX}{}{}.",
            receipt.claim_id.unwrap_or_default(),
            if receipt.deduplicated {
                " (already there; the approval is recorded as another confirmation)"
            } else {
                ""
            }
        ),
    )
}
