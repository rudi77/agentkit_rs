//! Der unveränderliche Snapshot: alle Datensätze plus die Indizes darauf.
//!
//! Ein [`GraphIndex`] wird nie an Ort und Stelle geändert. Der Schreiber baut aus
//! dem aktuellen Snapshot einen neuen ([`GraphIndex::with_ops`]) und tauscht ihn
//! ein; Leser halten so lange ihren alten `Arc` wie sie wollen. Daraus folgt
//! direkt die Snapshot-Isolation aus dem PRD: eine mehrstufige Traversierung
//! sieht garantiert einen konsistenten Stand, ohne Transaktionsklammer und ohne
//! irgendeinen Schreiber zu blockieren.
//!
//! Cost: a rebuild copies vectors of `Arc`s (pointer copies) and the hash
//! indexes (a flat copy of the keys). That is O(n) per mutation; the README
//! names the limit. The word tables for seed selection are only copied when a
//! commit adds an entity or changes its text (see `crate::seed_index`).

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::model::{
    name_key, ClaimId, EntityId, EpisodeId, GraphClaim, GraphEntity, GraphEpisode, GraphLayer,
    GraphRevision, GraphScope, GraphSource, GraphView, SourceId,
};
use crate::retrieval::TokenSet;
use crate::seed_index::{same_text, SeedHit, SeedIndex};

/// Die kleinste Einheit einer Änderung: ein vollständiger Datensatz.
///
/// Dieselbe Repräsentation dient dem Journal als Zeile und dem Index als
/// Anwendungsschritt — deshalb ist ein Replay nichts anderes als das Anwenden
/// derselben Ops in derselben Reihenfolge, und das Neuschreiben des Journals kann
/// den aktuellen Stand einfach als Op-Folge ausgeben.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum GraphOp {
    Entity(GraphEntity),
    Claim(GraphClaim),
    Source(GraphSource),
    Episode(GraphEpisode),
}

/// Alle Datensätze eines Stores zu einer Revision.
#[derive(Debug, Clone, Default)]
pub struct GraphIndex {
    revision: GraphRevision,
    entities: Vec<Arc<GraphEntity>>,
    claims: Vec<Arc<GraphClaim>>,
    sources: Vec<Arc<GraphSource>>,
    episodes: Vec<Arc<GraphEpisode>>,
    entity_pos: HashMap<EntityId, usize>,
    claim_pos: HashMap<ClaimId, usize>,
    source_pos: HashMap<SourceId, usize>,
    episode_pos: HashMap<EpisodeId, usize>,
    /// Normalisiertes Alias -> Positionen in `entities`.
    alias_pos: HashMap<String, Vec<usize>>,
    /// Entity-ID -> Positionen in `claims` (beide Richtungen; die Richtung steht
    /// im Claim selbst). Die Traversierung ist ungerichtet — „was hängt an X?"
    /// ist die Frage, nicht „was zeigt von X weg?".
    incident: HashMap<EntityId, Vec<usize>>,
    /// Behind an `Arc`, so that a commit without a change to an entity's text
    /// shares it with the previous snapshot.
    seeds: Arc<SeedIndex>,
}

impl GraphIndex {
    pub fn revision(&self) -> GraphRevision {
        self.revision
    }

    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    pub fn claim_count(&self) -> usize {
        self.claims.len()
    }

    pub fn source_count(&self) -> usize {
        self.sources.len()
    }

    pub fn episode_count(&self) -> usize {
        self.episodes.len()
    }

    /// Gesamtzahl der Datensätze — Maß für den Neuschreib-Schwellwert des Journals.
    pub fn record_count(&self) -> usize {
        self.entities.len() + self.claims.len() + self.sources.len() + self.episodes.len()
    }

    pub fn entity(&self, id: &str) -> Option<&Arc<GraphEntity>> {
        self.entity_pos.get(id).map(|p| &self.entities[*p])
    }

    pub fn claim(&self, id: &str) -> Option<&Arc<GraphClaim>> {
        self.claim_pos.get(id).map(|p| &self.claims[*p])
    }

    pub fn source(&self, id: &str) -> Option<&Arc<GraphSource>> {
        self.source_pos.get(id).map(|p| &self.sources[*p])
    }

    pub fn episode(&self, id: &str) -> Option<&Arc<GraphEpisode>> {
        self.episode_pos.get(id).map(|p| &self.episodes[*p])
    }

    /// Alle Entities in Einfügereihenfolge (= aufsteigende ID).
    pub fn entities(&self) -> impl Iterator<Item = &Arc<GraphEntity>> {
        self.entities.iter()
    }

    pub fn claims(&self) -> impl Iterator<Item = &Arc<GraphClaim>> {
        self.claims.iter()
    }

    pub fn episodes(&self) -> impl Iterator<Item = &Arc<GraphEpisode>> {
        self.episodes.iter()
    }

    /// Alle Quellen in Einfügereihenfolge.
    ///
    /// Bis dahin gab es nur den Einzel-Lookup [`GraphIndex::source`] — der
    /// reicht, solange man von einem Claim ausgeht. Wer den GANZEN Graphen
    /// ausgibt (`crate::export`), braucht die Quellen aber ohne vorherige
    /// Claim-Traversierung: eine Provenance-Anzeige löst `source_ids` selbst auf.
    pub fn sources(&self) -> impl Iterator<Item = &Arc<GraphSource>> {
        self.sources.iter()
    }

    /// Alle Claims, an denen die Entity beteiligt ist (Subjekt oder Objekt).
    pub fn incident_claims(&self, entity_id: &str) -> impl Iterator<Item = &Arc<GraphClaim>> {
        self.incident
            .get(entity_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .map(|p| &self.claims[*p])
    }

    /// What each entity (in the order of [`GraphIndex::entities`]) has in
    /// common with a question, hidden entities included.
    pub(crate) fn seed_hits(&self, question: &TokenSet) -> Vec<SeedHit> {
        self.seeds.hits(self.entities.len(), question)
    }

    /// Entities, deren normalisiertes Alias exakt passt — gefiltert auf die Sicht.
    pub fn by_alias(&self, alias: &str, view: &GraphView) -> Vec<&Arc<GraphEntity>> {
        let key = name_key(alias);
        let mut hits: Vec<&Arc<GraphEntity>> = self
            .alias_pos
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .map(|p| &self.entities[*p])
            .filter(|e| view.sees(e.layer, &e.scope))
            .collect();
        // Deterministische Auswahl: zuerst, wer auch in den Namenszusätzen
        // übereinstimmt (`C#` findet `C#` vor `C`, siehe `name_marks`), dann
        // höchste Sicht-Priorität, dann kanonisch vor vorläufig, dann die
        // ältere (kleinere) ID.
        hits.sort_by(|a, b| {
            let pa = view.position(a.layer, &a.scope).unwrap_or(usize::MAX);
            let pb = view.position(b.layer, &b.scope).unwrap_or(usize::MAX);
            let (ma, mb) = (!a.goes_by(alias), !b.goes_by(alias));
            ma.cmp(&mb)
                .then_with(|| pa.cmp(&pb))
                .then_with(|| layer_rank(a.layer).cmp(&layer_rank(b.layer)))
                .then_with(|| crate::model::id_order(&a.id).cmp(&crate::model::id_order(&b.id)))
        });
        hits
    }

    pub fn sees_entity(&self, id: &str, view: &GraphView) -> bool {
        self.entity(id)
            .is_some_and(|e| view.sees(e.layer, &e.scope))
    }

    pub fn sees_claim(&self, claim: &GraphClaim, view: &GraphView) -> bool {
        view.sees(claim.layer, &claim.scope)
    }

    /// Alle kanonischen `workspace`-Scopes im Bestand, sortiert nach ID.
    ///
    /// Ein Bundle aus der Zeit, als die Scope-ID der absolute Workspace-Pfad
    /// war, hält sein Wissen unter `workspace:<pfad>`. Wer daraus eine Sicht
    /// baut, nimmt diese Scopes lesend mit — nichts wird umgeschrieben.
    pub fn workspace_scopes(&self) -> Vec<GraphScope> {
        let mut scopes: Vec<GraphScope> = Vec::new();
        let canonical = self
            .entities
            .iter()
            .map(|e| (e.layer, &e.scope))
            .chain(self.claims.iter().map(|c| (c.layer, &c.scope)));
        for (layer, scope) in canonical {
            if layer == GraphLayer::Canonical
                && scope.kind == "workspace"
                && !scopes.contains(scope)
            {
                scopes.push(scope.clone());
            }
        }
        scopes.sort_by(|a, b| a.id.cmp(&b.id));
        scopes
    }

    /// Sichtbare Claims mit gleichem Subjekt und Prädikat in einem bestimmten Ziel
    /// — die Grundlage der Widerspruchsprüfung bei der Promotion.
    pub fn contradicting(
        &self,
        claim: &GraphClaim,
        layer: GraphLayer,
        scope: &GraphScope,
    ) -> Vec<&Arc<GraphClaim>> {
        self.incident_claims(&claim.subject)
            .filter(|c| c.id != claim.id && c.layer == layer && &c.scope == scope)
            .filter(|c| c.contradicts(claim))
            .collect()
    }

    /// Wendet eine Op-Folge an und gibt den neuen Snapshot zurück (Copy-on-Write).
    pub fn with_ops(&self, ops: &[GraphOp], revision: GraphRevision) -> GraphIndex {
        let mut next = self.clone();
        for op in ops {
            next.apply(op.clone());
        }
        next.revision = revision;
        next
    }

    /// Anwenden einer einzelnen Op — Upsert über die ID. Wird beim Replay des
    /// Journals und beim Commit über denselben Pfad benutzt.
    pub(crate) fn apply(&mut self, op: GraphOp) {
        match op {
            GraphOp::Entity(entity) => {
                let mut aliases = entity.aliases.clone();
                // Written before names of symbols had an alias of their own.
                for alias in aliases.iter_mut().filter(|alias| alias.is_empty()) {
                    *alias = name_key(&entity.canonical_name);
                }
                let pos = match self.entity_pos.get(&entity.id) {
                    Some(p) => {
                        let p = *p;
                        if !same_text(&self.entities[p], &entity) {
                            let old = Some(&*self.entities[p]);
                            Arc::make_mut(&mut self.seeds).update(p, old, &entity);
                        }
                        self.entities[p] = Arc::new(entity);
                        p
                    }
                    None => {
                        let p = self.entities.len();
                        Arc::make_mut(&mut self.seeds).update(p, None, &entity);
                        self.entity_pos.insert(entity.id.clone(), p);
                        self.entities.push(Arc::new(entity));
                        p
                    }
                };
                // Aliase werden nur ergänzt: ein Alias verschwindet im MVP nie,
                // und ein Eintrag zeigt weiterhin auf dieselbe Position.
                for alias in aliases {
                    let slot = self.alias_pos.entry(alias).or_default();
                    if !slot.contains(&pos) {
                        slot.push(pos);
                    }
                }
            }
            GraphOp::Claim(claim) => match self.claim_pos.get(&claim.id) {
                Some(p) => {
                    let p = *p;
                    // A promotion can lead to another entity of the same name.
                    let old = self.claims[p].clone();
                    for endpoint in [&old.subject, &old.object] {
                        if let Some(slot) = self.incident.get_mut(endpoint) {
                            slot.retain(|pos| *pos != p);
                        }
                    }
                    self.attach(p, &claim);
                    self.claims[p] = Arc::new(claim);
                }
                None => {
                    let pos = self.claims.len();
                    self.claim_pos.insert(claim.id.clone(), pos);
                    self.attach(pos, &claim);
                    self.claims.push(Arc::new(claim));
                }
            },
            GraphOp::Source(source) => match self.source_pos.get(&source.id) {
                Some(p) => self.sources[*p] = Arc::new(source),
                None => {
                    self.source_pos
                        .insert(source.id.clone(), self.sources.len());
                    self.sources.push(Arc::new(source));
                }
            },
            GraphOp::Episode(episode) => match self.episode_pos.get(&episode.id) {
                Some(p) => self.episodes[*p] = Arc::new(episode),
                None => {
                    self.episode_pos
                        .insert(episode.id.clone(), self.episodes.len());
                    self.episodes.push(Arc::new(episode));
                }
            },
        }
    }

    /// Lists the claim at `pos` under both its endpoints, in the order of the
    /// claims.
    fn attach(&mut self, pos: usize, claim: &GraphClaim) {
        for endpoint in [&claim.subject, &claim.object] {
            let slot = self.incident.entry(endpoint.clone()).or_default();
            if let Err(i) = slot.binary_search(&pos) {
                slot.insert(i, pos);
            }
        }
    }

    pub(crate) fn set_revision(&mut self, revision: GraphRevision) {
        self.revision = revision;
    }

    /// Der aktuelle Stand als Op-Folge — Grundlage für das Neuschreiben des
    /// Journals. Reihenfolge: Quellen und Entities vor den Claims, die sie
    /// referenzieren (nur der Lesbarkeit wegen; der Replay ist reihenfolgefrei).
    pub(crate) fn to_ops(&self) -> Vec<GraphOp> {
        let mut ops = Vec::with_capacity(self.record_count());
        ops.extend(self.sources.iter().map(|s| GraphOp::Source((**s).clone())));
        ops.extend(self.entities.iter().map(|e| GraphOp::Entity((**e).clone())));
        ops.extend(self.claims.iter().map(|c| GraphOp::Claim((**c).clone())));
        ops.extend(
            self.episodes
                .iter()
                .map(|e| GraphOp::Episode((**e).clone())),
        );
        ops
    }
}

/// Kanonisch schlägt vorläufig, wenn beide gleich priorisiert sichtbar sind.
fn layer_rank(layer: GraphLayer) -> u8 {
    match layer {
        GraphLayer::Canonical => 0,
        GraphLayer::Working => 1,
    }
}
