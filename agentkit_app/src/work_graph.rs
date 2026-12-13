//! Adapter: `agentkit_work::GraphGateway` über `agentkit_graph`.
//!
//! `agentkit_work` kennt `agentkit_graph` nicht (CLAUDE.md, Einbahnrichtung) —
//! dieser Adapter lebt deshalb hier, im einzigen Crate, das beide Bibliotheken
//! kennt (§25 des `agentkit-work`-Konzepts). Eigenes Modul statt in `lib.rs`
//! mitgeführt: die Verdrahtung von Schwarm und Graph in `lib.rs` betrifft den
//! NORMALEN Coding-Agenten, dieser Adapter ein eigenständiges Thema (Work
//! Items) mit eigenem Provenance-Kontrakt — ein Modul, ein Thema (Guidelines
//! §3).
//!
//! # Provenance-Kodierung
//!
//! [`agentkit_work::WorkProvenance`] trägt mehr Felder, als
//! [`agentkit_graph::SourceDraft`] hat. Statt etwas zu improvisieren, werden
//! ausschließlich VORHANDENE `GraphSource`-Felder wiederverwendet:
//!
//! - `run_id` (über [`GraphAccess::with_run_id`]) trägt `"work:<project_id>/<run_id>"`
//!   — Projekt UND Lauf in einem String; das Präfix `work:` unterscheidet ihn
//!   von Session-/Schwarm-Läufen anderer Quellen im selben Feld.
//! - `tool_call_id` trägt `"<work_item_id>/<attempt_id>"` — dieselbe Rolle wie
//!   bei einer normalen Aussage (die konkrete Handlung, die den Claim erzeugt
//!   hat), hier eben ein Work-Item-Versuch statt eines Tool-Aufrufs.
//! - `artifact_uri` trägt den ERSTEN bekannten Artefaktpfad dieses Versuchs
//!   (falls vorhanden).
//! - `excerpt` trägt die Repository-Revision (falls bekannt) plus die
//!   Belegstelle des Modells, klar durch ein Präfix getrennt.
//! - `agent_id`/`created_by` kommen automatisch aus `access.principal`
//!   (gesetzt über [`GraphAccess::as_principal`] mit `prov.agent_id`) — der
//!   Autor ist der WIRKLICHE Work-Agent, nicht "work" oder der Runtime-Prozess.
//!
//! # Belegprüfung (#142)
//!
//! Tripel und Belegstelle schreibt das Modell. Wäre `work_item` pauschal eine
//! fremde Quelle, machte jede bestandene Policy beliebigen Modelltext
//! kanonisch — auch solchen, den die Prüfung gar nicht berührt hat. Deshalb
//! gilt dieselbe Regel wie bei `graph_remember`: Quellentyp `work_item` (und
//! damit promotbar) nur, wenn die Belegstelle wörtlich in einem Tool-Ergebnis
//! DIESES Versuchs steht; sonst [`SELF_SOURCE`] mit denselben übrigen Feldern.
//! Das Buch dafür hängt [`with_attempt_evidence`] an die Registry jedes
//! Work-Agenten — ein eigenes je Versuch, sodass ein Versuch sich nicht mit
//! den Ergebnissen eines anderen belegen kann.

use std::cell::RefCell;
use std::sync::Arc;

use agentkit::{ExtraToolCtx, ExtraTools, ToolRegistry};
use agentkit_graph::{
    ClaimDraft, GraphAccess, GraphEvidence, GraphFederation, GraphQuery, GraphStore,
    GraphWriteCommand, SourceDraft, SELF_SOURCE,
};
use agentkit_work::{ClaimText, GraphGateway, WorkProvenance};

thread_local! {
    /// Das Belegbuch des Versuchs, dessen `work_claim` gerade auf diesem
    /// Thread läuft. Ein Thread-Local statt eines Felds am Adapter: der
    /// Adapter ist EIN Objekt für alle Versuche und Worker-Threads, und der
    /// Port (`GraphGateway::record_claims`) trägt kein Buch — `work_claim`
    /// ruft den Adapter aber synchron aus seinem Tool-Aufruf heraus, also auf
    /// dem Thread, auf dem der Wrapper aus [`with_attempt_evidence`] das Buch
    /// gesetzt hat.
    static ATTEMPT_EVIDENCE: RefCell<Option<GraphEvidence>> = const { RefCell::new(None) };
}

/// Setzt das Buch für die Dauer eines `work_claim`-Aufrufs und stellt den
/// vorigen Stand auch dann wieder her, wenn das Tool panikt.
struct EvidenceScope(Option<GraphEvidence>);

impl EvidenceScope {
    fn enter(evidence: &GraphEvidence) -> Self {
        EvidenceScope(ATTEMPT_EVIDENCE.replace(Some(evidence.clone())))
    }
}

impl Drop for EvidenceScope {
    fn drop(&mut self) {
        ATTEMPT_EVIDENCE.set(self.0.take());
    }
}

/// Ob `excerpt` im Buch des laufenden Versuchs wörtlich vorkommt. Ohne Buch
/// (z. B. ein Schwarm-Mitglied mit eigener Registry) belegt nichts.
fn attempt_confirms(excerpt: &str) -> bool {
    ATTEMPT_EVIDENCE.with_borrow(|evidence| {
        evidence
            .as_ref()
            .is_some_and(|evidence| evidence.confirms(excerpt))
    })
}

/// Hängt vor `inner` ein eigenes Belegbuch an die Registry jedes
/// Work-Agenten: es schneidet die Tools mit, die zu diesem Zeitpunkt schon
/// registriert sind (Coding-Tools; `work_*` zählt nicht, siehe
/// `agentkit_graph`), und steht `work_claim` während seines Aufrufs zur
/// Verfügung. Die Work-Tools registriert der Executor VOR dieser Closure.
pub fn with_attempt_evidence(inner: Option<ExtraTools>) -> ExtraTools {
    Arc::new(move |registry: &mut ToolRegistry, ctx: &ExtraToolCtx| {
        let evidence = GraphEvidence::default();
        evidence.watch(registry);
        registry.wrap("work_claim", |claim| {
            Arc::new(move |args| {
                let _scope = EvidenceScope::enter(&evidence);
                claim(args)
            })
        });
        if let Some(inner) = &inner {
            inner(registry, ctx);
        }
    })
}

/// Verbindet einen offenen Wissensgraphen mit der Work-Runtime.
pub struct WorkGraphAdapter {
    pub store: Arc<GraphStore>,
    /// Zugang MIT Schreibziel (sonst schlägt `record_claims` fehl — weicher
    /// Fehler aus Sicht des Modells, siehe `GraphGateway`-Vertrag). Respektiert
    /// `--graph-readonly` unverändert: ein Nur-Lese-Zugriff hat kein
    /// Schreibziel, `record_claims` liefert dann `Err` statt zu schreiben.
    pub access: GraphAccess,
    /// Das Benutzer-Bundle, falls angebunden — nur für den Recall. Schreiben
    /// und Befördern treffen immer das Projekt-Bundle.
    pub user: Option<Arc<GraphStore>>,
}

impl GraphGateway for WorkGraphAdapter {
    fn recall(&self, query: &str) -> Option<String> {
        let fed = GraphFederation::single(self.store.clone(), self.access.clone());
        let fed = match &self.user {
            Some(user) => fed.with_user(user.clone()),
            None => fed,
        };
        let hits = fed.search(&GraphQuery::text(query), true);
        (hits.claims > 0).then_some(hits.text)
    }

    fn promote(&self, claim_ids: &[String]) -> Result<usize, String> {
        // `access.promote` ist `None` ohne Promotionsziel (u. a.
        // '--graph-readonly') — `GraphWriteCommand::PromoteClaim` lehnte das
        // ohnehin je Claim mit `GraphError::Denied` ab (siehe
        // `agentkit_graph::write::write_target`/`promote_claim`), aber ein
        // einziger klarer Fehler VOR der Schleife ist besser als N identische
        // Fehlschläge für dieselbe Ursache.
        if !self.access.can_promote() {
            return Err(
                "dieser Zugriff darf nicht promotieren (kein Promotionsziel gesetzt, z. B. \
                 '--graph-readonly')"
                    .to_string(),
            );
        }
        // Eine Aussage ohne geprüften Beleg (siehe Moduldoku) bleibt
        // vorläufig — das ist ihr vorgesehener Ausgang, kein Fehlschlag. Als
        // Fehler gemeldet, journalte die Laufzeit kein `ClaimsPromoted`, und
        // jeder Resume versuchte es erneut, ohne je etwas zu ändern.
        let index = self.store.snapshot();
        let unbelegt = |claim_id: &String| {
            index.claim(claim_id).is_some_and(|claim| {
                !claim
                    .source_ids
                    .iter()
                    .filter_map(|id| index.source(id))
                    .any(|source| source.is_foreign())
            })
        };
        let mut promoted = 0usize;
        let mut failures = Vec::new();
        for claim_id in claim_ids.iter().filter(|id| !unbelegt(id)) {
            match self.store.submit(
                GraphWriteCommand::PromoteClaim {
                    claim_id: claim_id.clone(),
                },
                &self.access,
            ) {
                Ok(_) => promoted += 1,
                Err(e) => failures.push(format!("{claim_id}: {e}")),
            }
        }
        if failures.is_empty() {
            Ok(promoted)
        } else {
            Err(format!(
                "{promoted}/{} Claim(s) promotet — Fehler: {}",
                claim_ids.len(),
                failures.join("; ")
            ))
        }
    }

    fn record_claims(
        &self,
        prov: &WorkProvenance,
        claims: &[ClaimText],
    ) -> Result<Vec<String>, String> {
        // Siehe Moduldoku für die Kodierung von `run_id`/`tool_call_id`.
        let access = self
            .access
            .as_principal(&prov.agent_id)
            .with_run_id(&format!("work:{}/{}", prov.project_id, prov.run_id));

        let mut ids = Vec::with_capacity(claims.len());
        for claim in claims {
            let belegt = claim.excerpt.as_deref().is_some_and(attempt_confirms);
            let source_type = if belegt { "work_item" } else { SELF_SOURCE };
            let mut source = SourceDraft::new(source_type)
                .tool_call(&format!("{}/{}", prov.work_item_id, prov.attempt_id));
            if let Some(path) = prov.artifact_paths.first() {
                source = source.artifact(path);
            }
            if let Some(excerpt) = combined_excerpt(prov, claim) {
                source = source.excerpt(&excerpt);
            }

            let draft = ClaimDraft::new(&claim.subject, &claim.predicate, &claim.object, source)
                .confidence(claim.confidence);
            match self
                .store
                .submit(GraphWriteCommand::RecordClaim(draft), &access)
            {
                Ok(receipt) => ids.push(receipt.claim_id.unwrap_or_default()),
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(ids)
    }
}

/// Baut den `excerpt`-Text aus Repository-Revision (falls bekannt) und der
/// Belegstelle des Modells — beides passt in kein anderes `GraphSource`-Feld
/// (siehe Moduldoku), `excerpt` ist laut `SourceDraft`-Doku genau dafür da.
fn combined_excerpt(prov: &WorkProvenance, claim: &ClaimText) -> Option<String> {
    match (&prov.repository_revision, &claim.excerpt) {
        (Some(rev), Some(text)) => Some(format!("[rev {rev}] {text}")),
        (Some(rev), None) => Some(format!("[rev {rev}]")),
        (None, Some(text)) => Some(text.clone()),
        (None, None) => None,
    }
}
