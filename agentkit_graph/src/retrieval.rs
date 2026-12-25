//! Retrieval: von der Frage zum Ausschnitt.
//!
//! ```text
//! Frage ──► Seeds (Alias exakt, sonst Token-Overlap)
//!        ──► 1–2 Hops ungerichtet
//!        ──► Ranking (Distanz, Konfidenz, Status, Sicht-Priorität, Aktualität)
//!        ──► Token-Budget
//!        ──► <graph-context>
//! ```
//!
//! No model call and no embeddings: alias matches plus token overlap, the same
//! mechanics as agentkit's `recall`. The snapshot carries an in-memory inverted
//! index for the seeds (`crate::seed_index`). This keeps the read path
//! synchronous, offline and deterministic: same revision + same view + same
//! question ⇒ same order.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use agentkit::count_tokens_text;
use agentkit::memory::kuerze_mitte;

use crate::model::{
    id_order, name_key, normalize, tokens, ClaimStatus, EntityId, GraphClaim, GraphEntity,
    GraphRevision, GraphView,
};
use crate::store::GraphIndex;

/// Wie viel Graph vor den Auftrag gestellt wird — und ob der Zug protokolliert wird.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallPolicy {
    /// Recall vor jedem Zug. `false` = nur die Tools, kein automatischer Ausschnitt.
    pub automatic_recall: bool,
    pub max_claims: usize,
    /// Bewusst klein: der automatische Recall ist ein Anstoß, keine Wissensdumpe.
    /// Für alles Weitere hat das Modell `graph_search`.
    pub max_tokens: usize,
    /// Nach dem Zug eine Episode schreiben (nur mit Schreibziel).
    pub record_episode: bool,
}

impl Default for RecallPolicy {
    fn default() -> Self {
        RecallPolicy {
            automatic_recall: true,
            max_claims: 12,
            max_tokens: 800,
            record_episode: true,
        }
    }
}

impl RecallPolicy {
    /// Nur Tools, kein automatischer Recall und keine Episoden.
    pub fn tools_only() -> Self {
        RecallPolicy {
            automatic_recall: false,
            max_claims: 0,
            max_tokens: 0,
            record_episode: false,
        }
    }
}

/// Obergrenze für automatisch bestimmte Seeds. Mehr Startpunkte heißt fast immer
/// mehr Rauschen statt mehr Antwort.
const MAX_AUTO_SEEDS: usize = 6;

/// Länge des Wortstamms für den unscharfen Treffer. Deutsche Flexion hängt fast
/// immer hinten an ("parallele/parallelen", "Aufruf/Aufrufe"), und ein exakter
/// Token-Vergleich würde deshalb genau die Fragen verfehlen, die ein Agent
/// wirklich stellt. Fünf Zeichen sind der Kompromiss: lang genug, dass "Session"
/// und "Sequenz" auseinanderfallen, kurz genug für die üblichen Endungen.
const STEM_LEN: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub struct GraphQuery {
    /// Freitext (auch leer, wenn nur über `seeds` gefragt wird).
    pub text: String,
    /// Explizite Startpunkte: Entity-IDs oder Namen/Aliase.
    pub seeds: Vec<String>,
    pub max_hops: usize,
    pub max_entities: usize,
    pub max_claims: usize,
    pub max_tokens: usize,
    /// Leer = alle Status außer `retracted`. Sonst nur die genannten —
    /// Zurückgezogenes sieht nur, wer ausdrücklich danach fragt.
    pub include_statuses: Vec<ClaimStatus>,
}

impl Default for GraphQuery {
    fn default() -> Self {
        GraphQuery {
            text: String::new(),
            seeds: Vec::new(),
            max_hops: 2,
            max_entities: 20,
            max_claims: 30,
            max_tokens: 4000,
            include_statuses: Vec::new(),
        }
    }
}

impl GraphQuery {
    pub fn text(text: &str) -> Self {
        GraphQuery {
            text: text.to_string(),
            ..Default::default()
        }
    }

    pub fn seeded(entity: &str) -> Self {
        GraphQuery {
            seeds: vec![entity.to_string()],
            ..Default::default()
        }
    }

    pub fn hops(mut self, hops: usize) -> Self {
        self.max_hops = hops;
        self
    }

    pub fn limits(mut self, max_claims: usize, max_tokens: usize) -> Self {
        self.max_claims = max_claims;
        self.max_tokens = max_tokens;
        self
    }

    fn allows(&self, status: ClaimStatus) -> bool {
        if self.include_statuses.is_empty() {
            status != ClaimStatus::Retracted
        } else {
            self.include_statuses.contains(&status)
        }
    }
}

/// Ein Claim mit seinem Rang und seiner Entfernung zum nächsten Seed.
#[derive(Debug, Clone)]
pub struct ScoredClaim {
    pub claim: Arc<GraphClaim>,
    pub score: f32,
    pub hop: usize,
}

/// Das Ergebnis einer Abfrage — ein kleiner, in sich geschlossener Ausschnitt.
#[derive(Debug, Clone, Default)]
pub struct Subgraph {
    pub revision: GraphRevision,
    pub seeds: Vec<EntityId>,
    pub entities: Vec<Arc<GraphEntity>>,
    pub claims: Vec<ScoredClaim>,
    /// true ⇔ es gab mehr Treffer, als Claim- oder Token-Budget zuließen.
    pub truncated: bool,
    /// Longest name in characters that [`render`] shows in full. Only set if the
    /// best hit alone is longer than the token budget.
    pub max_name: Option<usize>,
}

impl Subgraph {
    pub fn is_empty(&self) -> bool {
        self.claims.is_empty()
    }
}

/// Volle Abfrage: Seeds bestimmen, traversieren, ranken, kürzen.
pub fn search(index: &GraphIndex, view: &GraphView, query: &GraphQuery) -> Subgraph {
    let seeds = find_seeds(index, view, query);
    neighborhood(index, view, &seeds, query)
}

/// Is this claim superseded by one with the same statement, because a promotion
/// found it there already? It says nothing new and would only take up space.
fn is_restated(index: &GraphIndex, view: &GraphView, claim: &GraphClaim) -> bool {
    let next = claim
        .superseded_by
        .as_deref()
        .and_then(|id| index.claim(id));
    claim.status == ClaimStatus::Superseded
        && next.is_some_and(|next| {
            index.sees_claim(next, view)
                && next.status != ClaimStatus::Superseded
                && (&next.subject, &next.object) == (&claim.subject, &claim.object)
                && name_key(&next.predicate) == name_key(&claim.predicate)
        })
}

/// Startpunkte einer Abfrage. Explizite `seeds` gewinnen; sonst entscheidet der
/// Token-Overlap mit Name, Aliasen, Typ und Beschreibung.
pub fn find_seeds(index: &GraphIndex, view: &GraphView, query: &GraphQuery) -> Vec<EntityId> {
    let mut seeds: Vec<EntityId> = Vec::new();
    for wanted in &query.seeds {
        if index.sees_entity(wanted, view) {
            push_unique(&mut seeds, wanted.clone());
        } else {
            // A promotion can leave an entity without claims behind. It must not
            // hide the one of the same name that the claims refer to now.
            let hits = index.by_alias(wanted, view);
            let says_something = |id: &str| {
                let mut claims = index.incident_claims(id);
                claims.any(|c| index.sees_claim(c, view))
            };
            let hit = hits.iter().find(|hit| says_something(&hit.id));
            if let Some(hit) = hit.or(hits.first()) {
                push_unique(&mut seeds, hit.id.clone());
            }
        }
    }
    if !seeds.is_empty() || query.text.trim().is_empty() {
        return seeds;
    }

    // Spaces at both ends, so that an alias only matches at TOKEN BOUNDARIES: as
    // a plain substring the alias `c` matched every question with a "c" in it
    // (`frustriert`) and made the entity a seed with +3.0.
    let needle = format!(" {} ", normalize(&query.text));
    let hits = index.seed_hits(&token_set(&query.text));
    let mut scored: Vec<(f32, usize, u64, &EntityId)> = Vec::new();
    for (entity, hit) in index.entities().zip(hits) {
        // Every exact match is a stem match too.
        if hit.stems == 0 && !hit.alias_start {
            continue;
        }
        let Some(priority) = view.position(entity.layer, &entity.scope) else {
            continue;
        };
        let mut score = overlap_score(hit.exact as usize, hit.stems as usize);
        // The whole name in the question is the strongest hint.
        if hit.alias_start && contains_alias(&needle, entity) {
            score += 3.0;
        }
        if score > 0.0 {
            scored.push((score, priority, id_order(&entity.id), &entity.id));
        }
    }
    // Names without a letter or digit have no tokens: a word is one of them, or
    // it is not.
    for word in query.text.split_whitespace() {
        if !normalize(word).is_empty() {
            continue;
        }
        // `??` is a name too, so the punctuation around a word goes step by step.
        let unquoted = word
            .trim_end_matches(['?', ','])
            .trim_matches(['`', '\'', '"']);
        let bare = word.trim_matches(['`', '\'', '"', ',', '?']);
        let named = [word, unquoted, bare]
            .into_iter()
            .filter(|name| !name_key(name).is_empty())
            .map(|name| index.by_alias(name, view))
            .find(|entities| !entities.is_empty());
        for entity in named.into_iter().flatten() {
            let Some(priority) = view.position(entity.layer, &entity.scope) else {
                continue;
            };
            let known = scored.iter().any(|(_, _, _, id)| **id == entity.id);
            if let Some(entity) = index.entity(&entity.id).filter(|_| !known) {
                scored.push((3.0, priority, id_order(&entity.id), &entity.id));
            }
        }
    }
    // Stable: entities that tie on all three keys keep their insertion order.
    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored
        .into_iter()
        .take(MAX_AUTO_SEEDS.min(query.max_entities.max(1)))
        .map(|(_, _, _, id)| id.clone())
        .collect()
}

/// Whether one of the entity's aliases occurs as a whole in `needle`, the
/// normalized question with a space at both ends.
fn contains_alias(needle: &str, entity: &GraphEntity) -> bool {
    entity
        .aliases
        .iter()
        .any(|alias| !alias.is_empty() && needle.contains(&format!(" {alias} ")))
}

/// Ungerichtete Traversierung um die Seeds herum, gerankt und budgetiert.
pub fn neighborhood(
    index: &GraphIndex,
    view: &GraphView,
    seeds: &[EntityId],
    query: &GraphQuery,
) -> Subgraph {
    let mut result = Subgraph {
        revision: index.revision(),
        seeds: seeds.to_vec(),
        ..Default::default()
    };
    if seeds.is_empty() {
        return result;
    }

    let mut hop_of: HashMap<EntityId, usize> = HashMap::new();
    for seed in seeds {
        hop_of.insert(seed.clone(), 0);
    }
    let mut frontier: Vec<EntityId> = seeds.to_vec();
    let mut found: Vec<(Arc<GraphClaim>, usize)> = Vec::new();
    let mut seen_claims: HashSet<String> = HashSet::new();

    for hop in 1..=query.max_hops.max(1) {
        let mut next: Vec<EntityId> = Vec::new();
        for entity_id in &frontier {
            for claim in index.incident_claims(entity_id) {
                if !index.sees_claim(claim, view) || !query.allows(claim.status) {
                    continue;
                }
                if query.include_statuses.is_empty() && is_restated(index, view, claim) {
                    continue;
                }
                if seen_claims.insert(claim.id.clone()) {
                    found.push((claim.clone(), hop));
                }
                let other = if &claim.subject == entity_id {
                    &claim.object
                } else {
                    &claim.subject
                };
                if !hop_of.contains_key(other) && hop_of.len() < query.max_entities.max(1) {
                    hop_of.insert(other.clone(), hop);
                    next.push(other.clone());
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }

    let total = index.revision().max(1) as f32;
    let query_tokens = token_set(&query.text);
    let mut scored: Vec<ScoredClaim> = found
        .into_iter()
        .map(|(claim, hop)| {
            let score = score_claim(index, view, &claim, hop, &query_tokens, total);
            ScoredClaim { claim, score, hop }
        })
        .collect();
    // Totale Ordnung: Score, dann numerische ID — nie „zufällig gleich".
    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| id_order(&a.claim.id).cmp(&id_order(&b.claim.id)))
            .then_with(|| a.claim.id.cmp(&b.claim.id))
    });

    // Budget: erst die Claim-Zahl, dann die Tokens der gerenderten Zeilen.
    let mut kept: Vec<ScoredClaim> = Vec::new();
    let mut used = 0usize;
    for item in scored {
        if kept.len() >= query.max_claims {
            result.truncated = true;
            break;
        }
        let mut cost = count_tokens_text(&render_claim(index, &item.claim, "", None));
        // At least one hit is always shown, but not at any length.
        if kept.is_empty() && cost > query.max_tokens {
            let mut limit = query.max_tokens * 2;
            loop {
                let line = render_claim(index, &item.claim, "", Some(limit));
                cost = count_tokens_text(&line);
                if cost <= query.max_tokens || limit < 40 {
                    break;
                }
                limit = limit * 3 / 4;
            }
            result.max_name = Some(limit);
        }
        if !kept.is_empty() && used + cost > query.max_tokens {
            result.truncated = true;
            break;
        }
        used += cost;
        kept.push(item);
    }

    // Nur die Entities, die im gekürzten Ergebnis wirklich vorkommen.
    let mut entity_ids: Vec<EntityId> = Vec::new();
    for item in &kept {
        push_unique(&mut entity_ids, item.claim.subject.clone());
        push_unique(&mut entity_ids, item.claim.object.clone());
    }
    result.entities = entity_ids
        .iter()
        .filter_map(|id| index.entity(id).cloned())
        .collect();
    result.claims = kept;
    result
}

/// Exact tokens plus their stems. Both overlap sites (seeds and ranking)
/// compare the same object, otherwise finding and ranking drift apart.
#[derive(Default)]
pub(crate) struct TokenSet {
    pub(crate) exact: HashSet<String>,
    pub(crate) stems: HashSet<String>,
}

pub(crate) fn token_set(text: &str) -> TokenSet {
    let mut exact = HashSet::new();
    let mut stems = HashSet::new();
    for token in tokens(text) {
        stems.insert(token.chars().take(STEM_LEN).collect::<String>());
        exact.insert(token);
    }
    TokenSet { exact, stems }
}

fn overlap(a: &TokenSet, b: &TokenSet) -> f32 {
    let exact = a.exact.intersection(&b.exact).count();
    let stems = a.stems.intersection(&b.stems).count();
    overlap_score(exact, stems)
}

/// An exact match counts fully, a match by stem only counts half.
fn overlap_score(exact: usize, stems: usize) -> f32 {
    exact as f32 + 0.5 * stems.saturating_sub(exact) as f32
}

fn score_claim(
    index: &GraphIndex,
    view: &GraphView,
    claim: &GraphClaim,
    hop: usize,
    query_tokens: &TokenSet,
    total_revision: f32,
) -> f32 {
    // Nähe zum Seed ist das stärkste Signal, dann die Belastbarkeit.
    let distance = 1.5 / hop as f32;
    let status = claim.status.rank_bonus();
    let priority = match view.position(claim.layer, &claim.scope) {
        Some(pos) => 0.5 / (pos as f32 + 1.0),
        None => 0.0,
    };
    // Aktualität über die Revision statt über die Uhr — deterministisch.
    let recency = 0.2 * (claim.updated_revision as f32 / total_revision);
    let mut text = claim.predicate.clone();
    for endpoint in [&claim.subject, &claim.object] {
        if let Some(entity) = index.entity(endpoint) {
            text.push(' ');
            text.push_str(&entity.canonical_name);
        }
    }
    let lexical = 0.25 * overlap(&token_set(&text), query_tokens);
    distance + claim.confidence + status + priority + recency + lexical
}

/// Serialisiert einen Ausschnitt für den Modellkontext.
///
/// Beschriftungen deutsch (Sprachkonvention), Werte in ihrer Wire-Schreibweise —
/// dieselben Zeichenketten, die das Modell in `graph_remember` zurückgibt.
pub fn render(index: &GraphIndex, subgraph: &Subgraph, include_sources: bool) -> String {
    render_parts(&[(index, subgraph, "")], include_sources)
}

/// Wie [`render`], aber über mehrere Graphen hinweg: jeder Teil bringt seinen
/// Index und das Präfix mit, das seine IDs im Ausschnitt tragen (siehe
/// `crate::federation`). Die Teile erscheinen in der gegebenen Reihenfolge;
/// die Revision im Kopf ist die des ersten.
pub(crate) fn render_parts(
    parts: &[(&GraphIndex, &Subgraph, &str)],
    include_sources: bool,
) -> String {
    let revision = parts.first().map_or(0, |(_, sub, _)| sub.revision);
    let total: usize = parts.iter().map(|(_, sub, _)| sub.claims.len()).sum();
    if total == 0 {
        return format!("<graph-context revision=\"{revision}\"/>");
    }
    let mut out = format!("<graph-context revision=\"{revision}\" claims=\"{total}\">\n");
    for (index, subgraph, prefix) in parts {
        for item in &subgraph.claims {
            let line = render_claim(index, &item.claim, prefix, subgraph.max_name);
            out.push_str(&line);
            if include_sources && !item.claim.source_ids.is_empty() {
                let all = &item.claim.source_ids;
                let mut ids: Vec<String> = all
                    .iter()
                    .take(SHOWN_SOURCES)
                    .map(|id| format!("{prefix}{}", short_id(id)))
                    .collect();
                if all.len() > SHOWN_SOURCES {
                    ids.push(format!("… (+{})", all.len() - SHOWN_SOURCES));
                }
                out.push_str(&format!("  Quellen: {}\n", ids.join(", ")));
            }
        }
    }
    if parts.iter().any(|(_, sub, _)| sub.truncated) {
        out.push_str("  … weitere Treffer wegen Budget weggelassen\n");
    }
    out.push_str("</graph-context>");
    out
}

/// Stored text for the model's context: on one line and without `<`, so that it
/// stays data inside the frame. The replacement looks alike and is ignored when
/// names are compared, so the model can still pass the name to a tool.
pub(crate) fn as_data(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '<' => '‹',
            '\u{2028}' | '\u{2029}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

/// So many sources of a claim are listed; the others are only counted.
const SHOWN_SOURCES: usize = 10;

/// An ID as this crate writes it is much shorter. One from an edited document
/// can have any length and would not count for the budget.
fn short_id(id: &str) -> String {
    match id.chars().count() > 64 {
        true => as_data(&kuerze_mitte(id, 40)),
        false => id.to_string(),
    }
}

fn render_claim(
    index: &GraphIndex,
    claim: &GraphClaim,
    prefix: &str,
    max_name: Option<usize>,
) -> String {
    let shown = |text: &str| match max_name {
        Some(max) => as_data(&kuerze_mitte(text, max)),
        None => as_data(text),
    };
    let name = |id: &str| {
        index
            .entity(id)
            .map(|e| shown(&e.canonical_name))
            .unwrap_or_else(|| short_id(id))
    };
    let mut line = format!(
        "[{prefix}{}] ({}) --[{}]--> ({})\n  Status: {} | Vertrauen: {:.2} | Ebene: {}\n",
        short_id(&claim.id),
        name(&claim.subject),
        shown(&claim.predicate),
        name(&claim.object),
        claim.status,
        claim.confidence,
        claim.layer,
    );
    if let Some(newer) = &claim.superseded_by {
        line.push_str(&format!("  Ersetzt durch: {prefix}{}\n", short_id(newer)));
    }
    line
}

fn push_unique(list: &mut Vec<EntityId>, id: EntityId) {
    if !list.contains(&id) {
        list.push(id);
    }
}
