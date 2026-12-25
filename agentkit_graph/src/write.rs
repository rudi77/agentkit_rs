//! Der Schreibpfad: Kommandos, ihre Prüfungen und die daraus entstehenden Ops.
//!
//! Alles hier ist eine reine Funktion über einem Snapshot ([`apply`]) — sie
//! entscheidet, WAS geschrieben wird, aber schreibt nicht selbst. Der Store
//! kümmert sich um Reihenfolge, Journal und Sichtbarkeit. Das macht den ganzen
//! Schreibpfad ohne Datei und ohne Nebenläufigkeit testbar.
//!
//! Bewusst **synchron**: ein Commit hängt eine Handvoll Zeilen an eine Datei und
//! tauscht einen `Arc` — das ist schneller als jede Warteschlange, die man
//! davorsetzen könnte. Damit entfallen Writer-Actor, Queue-Tiefe,
//! Revisions-Timeout und der ganze `Accepted`-vs-`Committed`-Zustandsraum:
//! kommt ein Receipt zurück, ist die Mutation sichtbar (Read-your-writes).

use crate::access::GraphAccess;
use crate::error::GraphError;
use crate::federation::USER_PREFIX;
use crate::model::{
    content_hash, name_key, name_marks, now_ms, Actor, ClaimId, ClaimStatus, EntityId, EpisodeId,
    GraphClaim, GraphEntity, GraphEpisode, GraphRevision, GraphSource, GraphTarget, GraphView,
    Retraction, SourceId, Verification,
};
use crate::store::index::{GraphIndex, GraphOp};

/// Die Herkunft einer Mutation. Pflicht — es gibt keinen Konstruktor für einen
/// Claim ohne Quelle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDraft {
    /// Freier Typ: `agent_turn`, `tool_result`, `document`, `test_run`, …
    pub source_type: String,
    pub excerpt: Option<String>,
    pub tool_call_id: Option<String>,
    pub artifact_uri: Option<String>,
}

impl SourceDraft {
    pub fn new(source_type: &str) -> Self {
        SourceDraft {
            source_type: source_type.to_string(),
            excerpt: None,
            tool_call_id: None,
            artifact_uri: None,
        }
    }

    pub fn excerpt(mut self, text: &str) -> Self {
        self.excerpt = Some(text.to_string());
        self
    }

    pub fn tool_call(mut self, id: &str) -> Self {
        self.tool_call_id = Some(id.to_string());
        self
    }

    pub fn artifact(mut self, uri: &str) -> Self {
        self.artifact_uri = Some(uri.to_string());
        self
    }
}

/// Ein zu schreibender Claim. Subjekt und Objekt sind **Namen**, keine IDs — die
/// Auflösung auf vorhandene Entities passiert im Schreibpfad (exakter Alias-Treffer,
/// sonst neue Entity).
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimDraft {
    pub subject: String,
    pub subject_type: Option<String>,
    pub predicate: String,
    pub object: String,
    pub object_type: Option<String>,
    pub status: ClaimStatus,
    pub confidence: f32,
    pub source: SourceDraft,
}

impl ClaimDraft {
    pub fn new(subject: &str, predicate: &str, object: &str, source: SourceDraft) -> Self {
        ClaimDraft {
            subject: subject.to_string(),
            subject_type: None,
            predicate: predicate.to_string(),
            object: object.to_string(),
            object_type: None,
            status: ClaimStatus::Observation,
            confidence: 0.6,
            source,
        }
    }

    pub fn status(mut self, status: ClaimStatus) -> Self {
        self.status = status;
        self
    }

    pub fn confidence(mut self, confidence: f32) -> Self {
        self.confidence = confidence;
        self
    }

    pub fn types(mut self, subject_type: &str, object_type: &str) -> Self {
        self.subject_type = Some(subject_type.to_string());
        self.object_type = Some(object_type.to_string());
        self
    }
}

/// Ein Ereignis („was ist passiert"), kein Wissen („was gilt").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeDraft {
    pub summary: String,
    pub source: SourceDraft,
}

impl EpisodeDraft {
    pub fn new(summary: &str, source: SourceDraft) -> Self {
        EpisodeDraft {
            summary: summary.to_string(),
            source,
        }
    }
}

/// Eine Aussage samt allem, was sie außerhalb ihres Bundles verständlich
/// macht: beide Endpunkte und ihre Quellen. Die IDs darin gelten nur im
/// Herkunfts-Bundle — wer sie übernimmt, vergibt eigene.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimExport {
    pub claim: GraphClaim,
    pub subject: GraphEntity,
    pub object: GraphEntity,
    pub sources: Vec<GraphSource>,
}

impl ClaimExport {
    /// Liest die Aussage aus `index`, sofern `access` sie sieht.
    pub fn read(
        index: &GraphIndex,
        claim_id: &str,
        access: &GraphAccess,
    ) -> Result<ClaimExport, GraphError> {
        let not_found = || GraphError::NotFound(format!("Claim '{claim_id}'"));
        let claim = index
            .claim(claim_id)
            .filter(|c| index.sees_claim(c, &access.view))
            .ok_or_else(not_found)?;
        let entity = |id: &str| {
            index
                .entity(id)
                .map(|e| (**e).clone())
                .ok_or_else(not_found)
        };
        Ok(ClaimExport {
            subject: entity(&claim.subject)?,
            object: entity(&claim.object)?,
            sources: claim
                .source_ids
                .iter()
                .filter_map(|id| index.source(id))
                .map(|s| (**s).clone())
                .collect(),
            claim: (**claim).clone(),
        })
    }
}

/// Die Mutationen des MVP. Mehr Kommandos gibt es erst, wenn es Erzeuger
/// dafür gibt — `support`/`contest` brauchen eine Konsolidierung, die es noch
/// nicht gibt (siehe README, „Nicht im Umfang").
#[derive(Debug, Clone, PartialEq)]
pub enum GraphWriteCommand {
    /// Beobachtung oder Hypothese in den Working-Scope schreiben.
    RecordClaim(ClaimDraft),
    /// Ereignis protokollieren (wird nie promotet, nie traversiert).
    RecordEpisode(EpisodeDraft),
    /// Vorläufigen Claim ins Promotion-Ziel übernehmen.
    PromoteClaim { claim_id: ClaimId },
    /// Claim als falsch markieren. Er bleibt als Evidenz lesbar und fällt aus
    /// dem Retrieval.
    RetractClaim { claim_id: ClaimId, reason: String },
    /// Eine bestätigte Aussage aus einem ANDEREN Bundle ins Promotionsziel
    /// übernehmen — der Weg vom Projekt- ins Benutzer-Wissen. Nur mit der
    /// Freigabe eines Menschen (`approved_by` muss `human:…` sein).
    AdoptClaim {
        export: Box<ClaimExport>,
        approved_by: Actor,
    },
}

/// Ergebnis einer committeten Mutation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GraphReceipt {
    /// Revision, ab der die Mutation für jeden Leser sichtbar ist.
    pub revision: GraphRevision,
    pub claim_id: Option<ClaimId>,
    pub episode_id: Option<EpisodeId>,
    /// Beteiligte Entities (neu angelegte und wiederverwendete).
    pub entity_ids: Vec<EntityId>,
    /// Claims, die durch eine Promotion ersetzt wurden.
    pub superseded: Vec<ClaimId>,
    /// true ⇔ ein vorhandener Claim wurde um eine Quelle ergänzt, statt einen
    /// zweiten mit gleichem Inhalt anzulegen.
    pub deduplicated: bool,
}

/// Fortlaufende IDs je Datensatzart. Liegt im Store hinter dem Schreib-Mutex;
/// die Vergabe ist damit lückenlos und über einen Neustart hinweg stabil
/// (das Journal-Replay setzt die Zähler auf das Maximum).
#[derive(Debug, Clone, Default)]
pub(crate) struct IdCounters {
    pub entity: u64,
    pub claim: u64,
    pub source: u64,
    pub episode: u64,
}

impl IdCounters {
    fn next_entity(&mut self) -> EntityId {
        self.entity += 1;
        format!("E-{}", self.entity)
    }
    fn next_claim(&mut self) -> ClaimId {
        self.claim += 1;
        format!("C-{}", self.claim)
    }
    fn next_source(&mut self) -> SourceId {
        self.source += 1;
        format!("S-{}", self.source)
    }
    fn next_episode(&mut self) -> EpisodeId {
        self.episode += 1;
        format!("EP-{}", self.episode)
    }

    /// Reserves an ID that is mentioned but not (or no longer) loaded, for
    /// example by a claim whose entity document was quarantined. Handing it out
    /// again would silently point that mention at another record. Anything
    /// that is not an ID of this crate is ignored, and so are numbers no
    /// counter can have reached: they would only exhaust it.
    pub(crate) fn reserve(&mut self, id: &str) {
        let Some((kind, number)) = crate::model::split_id(id) else {
            return;
        };
        let slot = match kind {
            "E" => &mut self.entity,
            "C" => &mut self.claim,
            "S" => &mut self.source,
            _ => &mut self.episode,
        };
        if number < u64::MAX / 2 {
            *slot = number.max(*slot);
        }
    }

    /// Zähler aus einer bereits vergebenen ID nachziehen (Journal-Replay).
    pub(crate) fn observe(&mut self, op: &GraphOp) {
        let (slot, id) = match op {
            GraphOp::Entity(e) => (&mut self.entity, &e.id),
            GraphOp::Claim(c) => (&mut self.claim, &c.id),
            GraphOp::Source(s) => (&mut self.source, &s.id),
            GraphOp::Episode(e) => (&mut self.episode, &e.id),
        };
        let n = crate::model::id_order(id);
        if n > *slot {
            *slot = n;
        }
    }
}

/// Prüft ein Kommando gegen Snapshot und Zugriff und liefert die zu schreibenden
/// Ops plus das Receipt. Schreibt nichts — der Aufrufer committet.
pub(crate) fn apply(
    index: &GraphIndex,
    command: GraphWriteCommand,
    access: &GraphAccess,
    revision: GraphRevision,
    ids: &mut IdCounters,
) -> Result<(Vec<GraphOp>, GraphReceipt), GraphError> {
    match command {
        GraphWriteCommand::RecordClaim(draft) => record_claim(index, draft, access, revision, ids),
        GraphWriteCommand::RecordEpisode(draft) => record_episode(draft, access, revision, ids),
        GraphWriteCommand::PromoteClaim { claim_id } => {
            promote_claim(index, &claim_id, access, revision)
        }
        GraphWriteCommand::RetractClaim { claim_id, reason } => {
            retract_claim(index, &claim_id, &reason, access, revision)
        }
        GraphWriteCommand::AdoptClaim {
            export,
            approved_by,
        } => adopt_claim(index, *export, approved_by, access, revision, ids),
    }
}

fn write_target(access: &GraphAccess) -> Result<GraphTarget, GraphError> {
    access.write.clone().ok_or_else(|| {
        GraphError::Denied("dieser Zugriff darf nur lesen (kein Schreibziel gesetzt)".into())
    })
}

/// The text itself, or a note in its place if it looks like it holds a key or
/// password: what is in the graph lies on disk and comes back in later prompts.
fn redacted(text: &str) -> &str {
    if crate::secrets::looks_like_secret(text) {
        crate::secrets::REDACTED
    } else {
        text
    }
}

/// The model can state the claim again without the value. A redacted name would
/// leave a claim that says nothing.
fn refuse_secret(subject: &str, predicate: &str, object: &str) -> Result<(), GraphError> {
    // `password` `=` `value` is harmless in each part, but not together.
    let whole = [
        format!("{subject} {predicate} {object}"),
        format!("{subject}{predicate}{object}"),
        format!("{subject}={object}"),
    ];
    let whole = match predicate {
        "=" | ":" | "is" | "ist" => &whole[..],
        _ => &whole[..1],
    };
    let parts = [subject, predicate, object].into_iter();
    if parts
        .chain(whole.iter().map(String::as_str))
        .any(crate::secrets::looks_like_secret)
    {
        return Err(GraphError::Invalid(
            "subject, predicate or object looks like a key or password and is not stored; \
             name the place where it is kept instead, without the value"
                .into(),
        ));
    }
    Ok(())
}

fn build_source(
    draft: &SourceDraft,
    access: &GraphAccess,
    revision: GraphRevision,
    ids: &mut IdCounters,
    at: u64,
) -> GraphSource {
    // Ein Auszug, der nach einem Geheimnis aussieht, wird nicht gespeichert —
    // an dieser einen Stelle, durch die jede Quelle geht (siehe `crate::secrets`).
    // Die Quelle selbst bleibt: DASS es einen Beleg gab, ist kein Geheimnis.
    let excerpt = draft.excerpt.as_deref().map(redacted);
    let artifact_uri = draft.artifact_uri.as_deref().map(redacted);
    let hash_input = format!(
        "{}|{}|{}|{}",
        draft.source_type,
        excerpt.unwrap_or(""),
        draft.tool_call_id.as_deref().unwrap_or(""),
        artifact_uri.unwrap_or("")
    );
    GraphSource {
        id: ids.next_source(),
        source_type: draft.source_type.clone(),
        // Autor und Lauf kommen IMMER aus dem Zugriff, nie aus dem Draft.
        agent_id: Some(Actor::from_principal(&access.principal)),
        run_id: access.run_id.clone(),
        tool_call_id: draft.tool_call_id.clone(),
        artifact_uri: artifact_uri.map(str::to_string),
        excerpt: excerpt.map(str::to_string),
        content_hash: content_hash(&hash_input),
        created_revision: revision,
        created_at: at,
    }
}

fn record_claim(
    index: &GraphIndex,
    draft: ClaimDraft,
    access: &GraphAccess,
    revision: GraphRevision,
    ids: &mut IdCounters,
) -> Result<(Vec<GraphOp>, GraphReceipt), GraphError> {
    let target = write_target(access)?;
    let subject = draft.subject.trim();
    let predicate = draft.predicate.trim();
    let object = draft.object.trim();
    if subject.is_empty() || predicate.is_empty() || object.is_empty() {
        return Err(GraphError::Invalid(
            "subject, predicate und object dürfen nicht leer sein".into(),
        ));
    }
    // An ID from a search result that means nothing here would become the name
    // of a new entity, and the statement would hang on that one.
    for name in [subject, object] {
        let local = name.strip_prefix(USER_PREFIX);
        let is_id = local
            .unwrap_or(name)
            .strip_prefix("E-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if is_id && (local.is_some() || !index.sees_entity(name, &access.view)) {
            let why = if local.is_some() {
                "is an entity of the user's knowledge, which has IDs of its own"
            } else {
                "is not an entity of this graph"
            };
            return Err(GraphError::Invalid(format!(
                "'{name}' {why}: give the name of the thing instead of the ID (if it is a \
                 name, add a word, e.g. 'error {name}')"
            )));
        }
    }
    refuse_secret(subject, predicate, object)?;
    // `confirmed` entsteht ausschließlich durch Promotion, `superseded` nur als
    // deren Nebenwirkung — sonst könnte ein Modell sich selbst kanonisieren.
    if !matches!(
        draft.status,
        ClaimStatus::Observation | ClaimStatus::Hypothesis
    ) {
        return Err(GraphError::Invalid(format!(
            "status '{}' kann nicht direkt geschrieben werden (nur observation oder hypothesis)",
            draft.status
        )));
    }

    let at = now_ms();
    let mut ops = Vec::new();
    let source = build_source(&draft.source, access, revision, ids, at);
    let source_id = source.id.clone();
    ops.push(GraphOp::Source(source));

    let mut fresh: Vec<(String, EntityId)> = Vec::new();
    let subject_id = resolve_or_create(
        index,
        access,
        &target,
        subject,
        draft.subject_type.as_deref(),
        revision,
        ids,
        at,
        &mut ops,
        &mut fresh,
    );
    let object_id = resolve_or_create(
        index,
        access,
        &target,
        object,
        draft.object_type.as_deref(),
        revision,
        ids,
        at,
        &mut ops,
        &mut fresh,
    );

    // Gleiche Aussage im selben Ziel? Dann bekommt sie nur eine weitere Quelle.
    // Zwei identische Claims nebeneinander wären kein zusätzliches Wissen,
    // sondern doppeltes Gewicht beim Ranking.
    let existing = equal_claim(index, &target, &subject_id, predicate, &object_id);

    if let Some(mut claim) = existing {
        if !claim.source_ids.contains(&source_id) {
            claim.source_ids.push(source_id);
        }
        claim.confidence = claim.confidence.max(draft.confidence.clamp(0.0, 1.0));
        // Observed after all. A later guess takes nothing back.
        if claim.status == ClaimStatus::Hypothesis && draft.status == ClaimStatus::Observation {
            claim.status = ClaimStatus::Observation;
        }
        claim.updated_revision = revision;
        let receipt = GraphReceipt {
            revision,
            claim_id: Some(claim.id.clone()),
            entity_ids: vec![subject_id, object_id],
            deduplicated: true,
            ..Default::default()
        };
        ops.push(GraphOp::Claim(claim));
        return Ok((ops, receipt));
    }

    let claim = GraphClaim {
        id: ids.next_claim(),
        subject: subject_id.clone(),
        predicate: predicate.to_string(),
        object: object_id.clone(),
        layer: target.layer,
        scope: target.scope.clone(),
        status: draft.status,
        confidence: draft.confidence.clamp(0.0, 1.0),
        source_ids: vec![source_id],
        created_by: Actor::from_principal(&access.principal),
        superseded_by: None,
        promoted_from: None,
        promoted_from_status: None,
        verified: Vec::new(),
        retracted: None,
        created_revision: revision,
        updated_revision: revision,
        created_at: at,
    };
    let receipt = GraphReceipt {
        revision,
        claim_id: Some(claim.id.clone()),
        entity_ids: vec![subject_id, object_id],
        ..Default::default()
    };
    ops.push(GraphOp::Claim(claim));
    Ok((ops, receipt))
}

/// The same statement in `target`, if it still holds. Replaced and retracted
/// ones stay as they are: who states them again gets a new, visible claim.
fn equal_claim(
    index: &GraphIndex,
    target: &GraphTarget,
    subject: &str,
    predicate: &str,
    object: &str,
) -> Option<GraphClaim> {
    index
        .incident_claims(subject)
        .find(|c| {
            c.layer == target.layer
                && c.scope == target.scope
                && c.subject == subject
                && c.object == object
                && name_key(&c.predicate) == name_key(predicate)
                && !matches!(c.status, ClaimStatus::Superseded | ClaimStatus::Retracted)
        })
        .map(|c| (**c).clone())
}

/// Entity-Auflösung ohne Modellaufruf: exakter Treffer auf einem normalisierten
/// Alias innerhalb der Sicht, sonst eine neue Entity im Schreibziel.
///
/// Bewusst nur exakt: eine falsche Verschmelzung ist über Multi-Hop-Abfragen
/// teuer, eine doppelte Entity dagegen billig reparierbar (Precision first).
#[allow(clippy::too_many_arguments)]
fn resolve_or_create(
    index: &GraphIndex,
    access: &GraphAccess,
    target: &GraphTarget,
    name: &str,
    entity_type: Option<&str>,
    revision: GraphRevision,
    ids: &mut IdCounters,
    at: u64,
    ops: &mut Vec<GraphOp>,
    fresh: &mut Vec<(String, EntityId)>,
) -> EntityId {
    let key = name_key(name);
    // Das Alias allein reicht nicht: `C`, `C#` und `C++` teilen sich `c`
    // (siehe `name_marks`). Verglichen wird deshalb Alias PLUS Zusätze.
    let marks = name_marks(name);
    let fresh_key = format!("{key}\u{0}{marks}");
    // Direkte ID-Referenz (`E-7`) — praktisch für Tools, die eine ID aus einem
    // vorherigen Ergebnis zurückgeben. First, because a new `E 7` has the same key.
    if index.sees_entity(name, &access.view) {
        return name.to_string();
    }
    // Innerhalb derselben Mutation neu angelegte Entity (Subjekt == Objekt).
    if let Some((_, id)) = fresh.iter().find(|(k, _)| k == &fresh_key) {
        return id.clone();
    }
    // `by_alias` stellt Treffer mit gleichen Zusätzen nach vorn — passt selbst
    // der erste nicht, gibt es diese Entity noch nicht.
    if let Some(hit) = index
        .by_alias(name, &access.view)
        .first()
        .filter(|hit| hit.goes_by(name))
    {
        return hit.id.clone();
    }
    let entity = GraphEntity {
        id: ids.next_entity(),
        canonical_name: name.to_string(),
        entity_type: entity_type.unwrap_or("thing").to_string(),
        description: None,
        aliases: vec![key.clone()],
        layer: target.layer,
        scope: target.scope.clone(),
        promoted_from: None,
        created_revision: revision,
        updated_revision: revision,
        created_at: at,
        extra: Default::default(),
    };
    let id = entity.id.clone();
    fresh.push((fresh_key, id.clone()));
    ops.push(GraphOp::Entity(entity));
    id
}

fn record_episode(
    draft: EpisodeDraft,
    access: &GraphAccess,
    revision: GraphRevision,
    ids: &mut IdCounters,
) -> Result<(Vec<GraphOp>, GraphReceipt), GraphError> {
    let target = write_target(access)?;
    let summary = draft.summary.trim();
    if summary.is_empty() {
        return Err(GraphError::Invalid("summary darf nicht leer sein".into()));
    }
    let at = now_ms();
    let source = build_source(&draft.source, access, revision, ids, at);
    let source_id = source.id.clone();
    let episode = GraphEpisode {
        id: ids.next_episode(),
        actor: Actor::from_principal(&access.principal),
        summary: redacted(summary).to_string(),
        scope: target.scope.clone(),
        source_ids: vec![source_id],
        created_revision: revision,
        created_at: at,
    };
    let receipt = GraphReceipt {
        revision,
        episode_id: Some(episode.id.clone()),
        ..Default::default()
    };
    Ok((
        vec![GraphOp::Source(source), GraphOp::Episode(episode)],
        receipt,
    ))
}

/// Promotion: ein vorläufiger Claim wird ins Ziel verschoben und dort bestätigt.
///
/// Der Datensatz behält seine ID — die Evidenz-Verknüpfung bleibt dieselbe.
/// An endpoint that the target already knows by name is not moved; the claim
/// then refers to the known entity.
/// If the target already has the same statement, that one gets the sources and
/// the confirmation, and the provisional claim is superseded by it.
///
/// Die Vorversion steht danach zwar noch im Journal, aber **nur bis zur ersten
/// Kompaktierung**: die schreibt über [`crate::store::GraphIndex::to_ops`] den
/// AKTUELLEN Index, und die Working-Zeile ist damit fort. Das Journal allein
/// ist deshalb KEIN belastbarer Audit-Trail (früher stand hier das Gegenteil).
/// Was die Promotion belegbar macht, steht am überlebenden Datensatz:
/// `promoted_from` (aus welchem Scope) und `promoted_from_status` (was er
/// vorher war). Abgesichert in
/// `tests/promotion.rs::die_promotions_spur_ueberlebt_die_kompaktierung`.
fn promote_claim(
    index: &GraphIndex,
    claim_id: &str,
    access: &GraphAccess,
    revision: GraphRevision,
) -> Result<(Vec<GraphOp>, GraphReceipt), GraphError> {
    let target = access
        .promote
        .clone()
        .ok_or_else(|| GraphError::Denied("dieser Zugriff darf nicht promotieren".into()))?;
    let claim = index
        .claim(claim_id)
        .filter(|c| index.sees_claim(c, &access.view))
        .ok_or_else(|| GraphError::NotFound(format!("Claim '{claim_id}'")))?;
    // Das Gate: dauerhaft wird nur, was eine Quelle außerhalb des Modells
    // hat. Jede Aussage bekommt automatisch eine Quelle — „mindestens eine"
    // war deshalb immer erfüllt, und ein Modell konnte seine eigenen
    // Vermutungen kanonisieren.
    let foreign = claim
        .source_ids
        .iter()
        .filter_map(|id| index.source(id))
        .any(|source| source.is_foreign());
    if !foreign {
        return Err(GraphError::Invalid(format!(
            "Claim '{claim_id}' hat keine fremde Quelle (Tool-Ergebnis, Dokument, Testlauf) \
             und kann nicht promotet werden — die eigene Aussage des Modells belegt nichts"
        )));
    }
    if claim.status == ClaimStatus::Superseded {
        return Err(GraphError::Invalid(format!(
            "Claim '{claim_id}' wurde bereits ersetzt"
        )));
    }
    if claim.status == ClaimStatus::Retracted {
        return Err(GraphError::Invalid(format!(
            "Claim '{claim_id}' wurde zurückgezogen"
        )));
    }
    if claim.layer == target.layer && claim.scope == target.scope {
        return Err(GraphError::Invalid(format!(
            "Claim '{claim_id}' liegt bereits in {target}"
        )));
    }

    let mut ops = Vec::new();
    let provisional = (**claim).clone();
    let mut claim = provisional.clone();
    let in_target = GraphView::new(vec![target.clone()]);

    // Beide Endpunkte müssen mitwandern, sonst zeigte ein kanonischer Claim auf
    // Entities, die mit dem Working-Scope verschwinden.
    for endpoint in [&mut claim.subject, &mut claim.object] {
        if let Some(entity) = index.entity(endpoint) {
            if entity.layer != target.layer || entity.scope != target.scope {
                // Another session may have brought the same entity there. With two
                // of them, a contradiction between their claims would go unnoticed.
                let known = index
                    .by_alias(&entity.canonical_name, &in_target)
                    .into_iter()
                    .next()
                    .filter(|known| known.goes_by(&entity.canonical_name));
                if let Some(known) = known {
                    *endpoint = known.id.clone();
                    continue;
                }
                let mut moved = (**entity).clone();
                // Woher sie kam, bevor sie mitwanderte — siehe
                // `GraphEntity::promoted_from`. Nur beim ERSTEN Umzug setzen:
                // eine schon einmal promotete Entity soll ihren Ursprung
                // behalten, nicht die letzte Zwischenstation.
                moved.promoted_from.get_or_insert(moved.scope.clone());
                moved.layer = target.layer;
                moved.scope = target.scope.clone();
                moved.updated_revision = revision;
                ops.push(GraphOp::Entity(moved));
            }
        }
    }

    let known = equal_claim(
        index,
        &target,
        &claim.subject,
        &claim.predicate,
        &claim.object,
    );
    let deduplicated = known.is_some();
    let mut superseded = Vec::new();
    let mut promoted = match known {
        // Known from an earlier session: one more confirmation with its sources,
        // not a second copy, which would survive a retraction of the first.
        Some(mut known) => {
            for id in &claim.source_ids {
                if !known.source_ids.contains(id) {
                    known.source_ids.push(id.clone());
                }
            }
            known.confidence = known.confidence.max(claim.confidence);
            known.updated_revision = revision;
            if known.status != ClaimStatus::Confirmed {
                // A shared working scope can hold it as an observation.
                known.promoted_from = Some(claim.scope.clone());
                known.promoted_from_status = Some(known.status);
                known.status = ClaimStatus::Confirmed;
            }
            let mut merged = provisional;
            merged.status = ClaimStatus::Superseded;
            merged.superseded_by = Some(known.id.clone());
            merged.updated_revision = revision;
            superseded.push(merged.id.clone());
            ops.push(GraphOp::Claim(merged));
            known
        }
        None => {
            let mut promoted = claim;
            // Die Spur der Promotion gehört an den DATENSATZ, nicht ins Journal: die
            // Kompaktierung schreibt nur den aktuellen Stand (`GraphIndex::to_ops`),
            // die Working-Zeile ist danach fort. Herkunfts-Scope und vorheriger Status
            // zusammen beantworten die eigentliche Audit-Frage — war das hier einmal
            // eine Vermutung?
            promoted.promoted_from = Some(promoted.scope.clone());
            promoted.promoted_from_status = Some(promoted.status);
            promoted.layer = target.layer;
            promoted.scope = target.scope.clone();
            promoted.status = ClaimStatus::Confirmed;
            promoted.updated_revision = revision;
            promoted
        }
    };

    // Widersprüche im Ziel werden nicht überschrieben, sondern als ersetzt
    // markiert — die alte Aussage bleibt als Evidenz lesbar.
    for other in index.contradicting(&promoted, target.layer, &target.scope) {
        if matches!(
            other.status,
            ClaimStatus::Superseded | ClaimStatus::Retracted
        ) {
            continue;
        }
        let mut old = (**other).clone();
        old.status = ClaimStatus::Superseded;
        old.superseded_by = Some(promoted.id.clone());
        old.updated_revision = revision;
        superseded.push(old.id.clone());
        ops.push(GraphOp::Claim(old));
    }

    // `promoted_from`/`promoted_from_status` sagen nur, WOHER ein Claim kam —
    // nicht, WER ihn WANN kanonisiert hat. Genau das ist die Frage, die ein
    // Audit stellt, und genau daraus leitet ein OKF-Konsument den Trust-Tier
    // ab (Spec §5.3). Angehängt statt ersetzt: eine zweite, unabhängige
    // Promotion desselben Claims (z. B. durch einen anderen Principal nach
    // erneuter Prüfung) ist laut Spec §5.2 genau der Sinn der Liste, keine
    // Korrektur der ersten.
    promoted.verified.push(Verification {
        by: Actor::from_principal(&access.principal),
        at: now_ms(),
    });
    let receipt = GraphReceipt {
        revision,
        claim_id: Some(promoted.id.clone()),
        entity_ids: vec![promoted.subject.clone(), promoted.object.clone()],
        superseded,
        deduplicated,
        ..Default::default()
    };
    ops.push(GraphOp::Claim(promoted));
    Ok((ops, receipt))
}

/// Zurückziehen: der Claim bleibt, wo er ist, und bekommt Status und Grund.
///
/// Dieselbe Idee wie `superseded` — nichts wird gelöscht, die Aussage bleibt
/// als Evidenz lesbar —, nur ohne Nachfolger. Zurückziehen darf, wer an der
/// Stelle auch schreiben dürfte: Vorläufiges im eigenen Schreibziel,
/// Dauerhaftes im eigenen Promotionsziel.
fn retract_claim(
    index: &GraphIndex,
    claim_id: &str,
    reason: &str,
    access: &GraphAccess,
    revision: GraphRevision,
) -> Result<(Vec<GraphOp>, GraphReceipt), GraphError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(GraphError::Invalid(
            "reason darf nicht leer sein — ohne Grund wird nichts zurückgezogen".into(),
        ));
    }
    let claim = index
        .claim(claim_id)
        .filter(|c| index.sees_claim(c, &access.view))
        .ok_or_else(|| GraphError::NotFound(format!("Claim '{claim_id}'")))?;
    let owns = |target: &Option<GraphTarget>| {
        target
            .as_ref()
            .is_some_and(|t| t.layer == claim.layer && t.scope == claim.scope)
    };
    if !owns(&access.write) && !owns(&access.promote) {
        return Err(GraphError::Denied(format!(
            "Claim '{claim_id}' liegt in {}@{}, wo dieser Zugriff nicht schreiben darf",
            claim.layer, claim.scope
        )));
    }
    if claim.status == ClaimStatus::Retracted {
        return Err(GraphError::Invalid(format!(
            "Claim '{claim_id}' wurde bereits zurückgezogen"
        )));
    }

    let mut retracted = (**claim).clone();
    retracted.status = ClaimStatus::Retracted;
    retracted.retracted = Some(Retraction {
        by: Actor::from_principal(&access.principal),
        at: now_ms(),
        reason: redacted(reason).to_string(),
    });
    retracted.updated_revision = revision;
    let receipt = GraphReceipt {
        revision,
        claim_id: Some(retracted.id.clone()),
        entity_ids: vec![retracted.subject.clone(), retracted.object.clone()],
        ..Default::default()
    };
    Ok((vec![GraphOp::Claim(retracted)], receipt))
}

/// Übernimmt eine Aussage aus einem anderen Bundle ins Promotionsziel.
///
/// Anders als [`promote_claim`] wandert hier nichts: das Herkunfts-Bundle
/// bleibt, wie es ist, und im Ziel entstehen neue Datensätze mit eigenen IDs
/// (die IDs zweier Bundles überlappen). Übernommen wird nur Bestätigtes mit
/// fremder Quelle, und nur dessen fremde Quellen — was im Projekt schon nicht
/// als Beleg zählte, wird eine Ebene höher nicht dazu.
///
/// Die Schwelle ist bewusst höher als bei der Promotion: Wissen über EIN
/// Projekt erreicht danach JEDES andere. Deshalb verlangt das Kommando einen
/// Menschen als Freigebenden; kein Tool erzeugt es.
fn adopt_claim(
    index: &GraphIndex,
    export: ClaimExport,
    approved_by: Actor,
    access: &GraphAccess,
    revision: GraphRevision,
    ids: &mut IdCounters,
) -> Result<(Vec<GraphOp>, GraphReceipt), GraphError> {
    let target = access
        .promote
        .clone()
        .ok_or_else(|| GraphError::Denied("dieser Zugriff darf nicht promotieren".into()))?;
    if !approved_by.is_human() {
        return Err(GraphError::Denied(format!(
            "die Übernahme braucht die Freigabe eines Menschen, nicht von '{approved_by}'"
        )));
    }
    let origin = export.claim;
    if origin.status != ClaimStatus::Confirmed {
        return Err(GraphError::Invalid(format!(
            "Claim '{}' ist '{}' — übernommen wird nur bestätigtes Wissen",
            origin.id, origin.status
        )));
    }
    // The other bundle may be older than the check.
    refuse_secret(
        &export.subject.canonical_name,
        &origin.predicate,
        &export.object.canonical_name,
    )?;
    let foreign: Vec<&GraphSource> = export.sources.iter().filter(|s| s.is_foreign()).collect();
    if foreign.is_empty() {
        return Err(GraphError::Invalid(format!(
            "Claim '{}' hat keine fremde Quelle und kann nicht übernommen werden",
            origin.id
        )));
    }

    let at = now_ms();
    let mut ops = Vec::new();
    let mut source_ids = Vec::new();
    for source in foreign {
        let mut copy = source.clone();
        copy.id = ids.next_source();
        copy.created_revision = revision;
        for text in [&mut copy.excerpt, &mut copy.artifact_uri] {
            *text = text.as_deref().map(|t| redacted(t).to_string());
        }
        source_ids.push(copy.id.clone());
        ops.push(GraphOp::Source(copy));
    }

    // Im Ziel wird nur im Ziel aufgelöst: die Sicht des Zugriffs kann weiter
    // reichen, eine Entity von dort darf aber nicht Endpunkt werden.
    let target_view = GraphView::new(vec![target.clone()]);
    let target_access = GraphAccess {
        view: target_view,
        ..access.clone()
    };
    let mut fresh: Vec<(String, EntityId)> = Vec::new();
    let mut endpoint = |entity: &GraphEntity, ops: &mut Vec<GraphOp>, ids: &mut IdCounters| {
        resolve_or_create(
            index,
            &target_access,
            &target,
            &entity.canonical_name,
            Some(&entity.entity_type),
            revision,
            ids,
            at,
            ops,
            &mut fresh,
        )
    };
    let subject_id = endpoint(&export.subject, &mut ops, ids);
    let object_id = endpoint(&export.object, &mut ops, ids);

    let verification = Verification {
        by: approved_by,
        at,
    };
    let existing = equal_claim(index, &target, &subject_id, &origin.predicate, &object_id);
    let deduplicated = existing.is_some();
    let adopted = match existing {
        // Schon da: die erneute Freigabe ist eine weitere Bestätigung.
        Some(mut claim) => {
            claim.source_ids.extend(source_ids);
            claim.confidence = claim.confidence.max(origin.confidence);
            claim.verified.push(verification);
            claim.updated_revision = revision;
            claim
        }
        None => GraphClaim {
            id: ids.next_claim(),
            subject: subject_id.clone(),
            predicate: origin.predicate.clone(),
            object: object_id.clone(),
            layer: target.layer,
            scope: target.scope.clone(),
            status: ClaimStatus::Confirmed,
            confidence: origin.confidence,
            source_ids,
            created_by: origin.created_by.clone(),
            superseded_by: None,
            promoted_from: Some(origin.scope.clone()),
            promoted_from_status: Some(origin.status),
            verified: vec![verification],
            retracted: None,
            created_revision: revision,
            updated_revision: revision,
            created_at: at,
        },
    };

    let mut superseded = Vec::new();
    for other in index.contradicting(&adopted, target.layer, &target.scope) {
        if matches!(
            other.status,
            ClaimStatus::Superseded | ClaimStatus::Retracted
        ) {
            continue;
        }
        let mut old = (**other).clone();
        old.status = ClaimStatus::Superseded;
        old.superseded_by = Some(adopted.id.clone());
        old.updated_revision = revision;
        superseded.push(old.id.clone());
        ops.push(GraphOp::Claim(old));
    }

    let receipt = GraphReceipt {
        revision,
        claim_id: Some(adopted.id.clone()),
        entity_ids: vec![subject_id, object_id],
        superseded,
        deduplicated,
        ..Default::default()
    };
    ops.push(GraphOp::Claim(adopted));
    Ok((ops, receipt))
}
