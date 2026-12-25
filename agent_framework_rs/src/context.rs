//! ManagedContext — ctxman als Context-Manager des Agent-Loops (Feature `ctxman`).
//!
//! Ersetzt für lange Läufe die naive `compact()`-Strategie der [`ShortTermMemory`]
//! durch das volle ctxman-Modell (`../ctxman_rs`):
//!
//! - **Watermarks** statt harter Budget-Grenze: soft ⇒ Minor GC (große Tool-Ergebnisse
//!   werden verlustfrei in den Blob Store externalisiert), hard ⇒ Major GC
//!   (LLM-Compaction mit vorgelagerter Fact-Promotion), emergency ⇒ synchrone Eviction.
//! - **Page Fault**: der Agent bekommt das Tool `expand_context_ref` und kann
//!   ausgelagerte Inhalte gezielt zurückholen.
//! - **Promotion**: durable facts move into a JSONL file in the `LongTermMemory`
//!   format BEFORE every lossy compaction; a later session that opens that file
//!   as its `LongTermMemory` finds them with `recall`.
//! - **Snapshot-Persistenz**: der komplette Kontext überlebt Prozess-Neustarts
//!   (`state_dir/snapshot.json` + content-adressierter Blob Store).
//!   `state_dir/snapshot.history.json` names the message history the snapshot
//!   mirrors, so that a snapshot the session file has moved on from is not resumed.
//!
//! ctxman ruft nie selbst ein LLM auf (Spec Non-Goal N1) — [`LlmCompactionModel`]
//! implementiert dessen `CompactionModel`-Trait über das [`Llm`]-Trait des Agenten.
//!
//! Bewusst KEIN eigener Ausführungspfad: der Agent-Loop bleibt die eine Schleife.
//! Ist ein `ManagedContext` gesetzt, liefert [`ManagedContext::messages`] die
//! Provider-Messages (deterministisch gerendert von ctxman) statt
//! `ShortTermMemory::messages`; alle Appends laufen zusätzlich hierher.

use crate::llm::{Llm, ModelUsage, Usage};
use crate::memory::is_system_prompt;
use crate::tools::{CarrierId, ToolRegistry};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ctxman::compaction::{
    CompactionModel, CompactionRequest, CompactionResult, FACT_EXTRACTION_TEMPLATE_ID,
};
use ctxman::domain::{PolicyConfig, RenderScope, Role, SegmentState, WatermarkLevel};
use ctxman::events::JsonlEventSink;
use ctxman::gc::GcLevel;
use ctxman::promotion::{PromotedFact, PromotionSink};
use ctxman::storage::{FileSystemBlobStore, InMemoryBlobStore};
use ctxman::tokenization::{HeuristicTokenCounter, TokenCounter};
use ctxman::{
    AppendContent, AppendRequest, ContextSession, CtxmanError, CtxmanServices, RenderOptions,
    StaticSegmentSpec,
};

#[cfg(feature = "tiktoken")]
use ctxman::tokenization::TiktokenCounter;

/// Default-Tokenizer der Policy: mit Feature `tiktoken` die provider-genaue
/// o200k_base-Kodierung (GPT-4o/5-Familie), sonst die Zeichen-Heuristik. Der Name
/// steht als ehrliches Metadatum in der Policy UND wählt den echten Counter aus.
#[cfg(feature = "tiktoken")]
const DEFAULT_TOKENIZER: &str = "o200k";
#[cfg(not(feature = "tiktoken"))]
const DEFAULT_TOKENIZER: &str = "heuristic";

/// Lebensdauer eines `tool_result` in Zügen — agentkits Abweichung von der
/// Spec-Default-Policy (dort 2). Begründung bei der Zuweisung in `build_policy`.
const TOOL_RESULT_TTL: u32 = 12;

/// Above Soft, TTL evictions wait until the oldest expired segment is this many
/// turns past its TTL, and then go together in one Minor GC.
///
/// Reason (issue #315): every eviction changes the rendered history in the
/// middle, so the provider's prompt cache only reuses the part in front of it.
/// Evicting each result on the turn it expires broke the request prefix on
/// 26 of 28 turns above Soft (`tests/ctx_prefix_stability.rs`); with this
/// window it breaks on at most every fourth turn. An expired result stays at
/// most `TTL_EVICTION_BATCH_TURNS - 1` turns longer, never shorter. Hard
/// evicts the deferred segments before it compacts; Emergency, `/compact` and
/// a render over budget still evict at once.
const TTL_EVICTION_BATCH_TURNS: u32 = 4;

/// Shorter results stay in the paired `tool_result` segment.
const SPLIT_KIND_MIN_CHARS: usize = 400;

/// Konfiguration des [`ManagedContext`] (CLI/TUI: `--ctx DIR` / `--ctx-budget N` /
/// `--ctx-policy FILE` / `--ctx-compaction-model NAME`).
pub struct ManagedContextConfig {
    /// Zustandsverzeichnis: `snapshot.json`, `blobs/` und `facts.jsonl` liegen hier.
    pub state_dir: PathBuf,
    /// Modell-Kontext-Budget B in Tokens (Watermarks: 0,60·B / 0,80·B / 0,95·B).
    pub budget_tokens: u32,
    /// Ab dieser Größe wird ein Tool-Ergebnis externalisiert (Summary + Ref bleibt).
    pub externalize_threshold_tokens: u32,
    /// Target of the fact promotion (JSONL in the `LongTermMemory` format).
    /// `None` ⇒ `state_dir/facts.jsonl`. Point it at the agent's
    /// `LongTermMemory` file so `recall` finds the facts in the next session.
    pub facts_path: Option<PathBuf>,
    /// Partielles JSON-Overlay über die Default-Policy (`--ctx-policy FILE`):
    /// nur die angegebenen Felder werden überschrieben, Objekte rekursiv gemergt
    /// (z. B. `{"kinds": {"tool_result": {"ttl_turns": 5}}}` lässt `externalize`
    /// unangetastet). Unbekannte Felder und inkonsistente Watermarks sind Fehler.
    pub policy_overlay: Option<Value>,
    /// Ehrliches Metadatum `compaction.model` in der Policy: welches Modell
    /// kompaktiert wirklich? `None` ⇒ "agent-llm" (das LLM des Agenten).
    pub compaction_model_label: Option<String>,
    /// Separates LLM nur für Compaction/Fact-Extraction
    /// (`--ctx-compaction-model`); `None` ⇒ das Agent-LLM übernimmt beides.
    pub compaction_llm: Option<Arc<dyn Llm>>,
}

/// Whether the Minor GC recommended at Soft should run on this turn.
///
/// Externalization (lossless, the main point of the Soft GC) always runs, and
/// that run also takes every expired segment with it. TTL evictions alone
/// (clean-page and unit) are batched: they run only once one of them is
/// [`TTL_EVICTION_BATCH_TURNS`] turns overdue, and then the Minor GC takes
/// every expired segment in the same pass. Batching stops at half way from
/// Soft to Hard: from there on, expired segments go at once. If a single turn
/// still jumps into Hard, [`ManagedContext::render`] evicts the deferred
/// segments before it compacts (see [`deferred_ttl_evictions`]). ctxman itself stays
/// spec-faithful; this only decides when the host acts on the recommendation.
fn soft_minor_gc_due(s: &ContextSession, tokens_total: i64) -> bool {
    let policy = s.session().policy();
    let watermarks = &policy.watermarks;
    let batch_ceiling = f64::from(policy.budget_tokens) * (watermarks.soft + watermarks.hard) / 2.0;
    if tokens_total as f64 >= batch_ceiling {
        return true;
    }
    let plan = ctxman::gc::plan_full(s.segments(), policy, s.session().current_turn());
    !plan.externalization_candidates.is_empty()
        || max_ttl_overdue(s, &plan) >= TTL_EVICTION_BATCH_TURNS
}

/// How many turns the most overdue segment that `plan` TTL-evicts is past its
/// TTL (`0`: the plan evicts nothing by TTL). `1` means it expired on this
/// turn; more means an earlier Soft render deferred it.
///
/// One pass over the segments, so the check stays linear in the session size.
fn max_ttl_overdue(s: &ContextSession, plan: &ctxman::gc::MinorCollectionPlan) -> u32 {
    let ids: HashSet<ulid::Ulid> = plan
        .clean_page_evicted
        .iter()
        .chain(plan.unit_evicted.iter().flat_map(|u| u.segment_ids.iter()))
        .copied()
        .collect();
    if ids.is_empty() {
        return 0;
    }
    let policy = s.session().policy();
    let turn = s.session().current_turn();
    s.segments()
        .iter()
        .filter(|segment| ids.contains(&segment.id()))
        // A unit's tool_call has no TTL of its own; its result carries it.
        .filter_map(|segment| {
            let ttl = policy.kinds.get(segment.kind())?.ttl_turns?;
            Some(
                turn.saturating_sub(segment.last_referenced_turn())
                    .saturating_sub(ttl),
            )
        })
        .max()
        .unwrap_or(0)
}

/// Whether Soft renders deferred TTL evictions that are still pending: some
/// segment the Minor GC would evict expired on an earlier turn. Checked at
/// Hard, so that batching never makes a lossy compaction necessary.
fn deferred_ttl_evictions(s: &ContextSession) -> bool {
    let plan = ctxman::gc::collect_emergency_no_io(
        s.segments(),
        s.session().policy(),
        s.session().current_turn(),
    );
    max_ttl_overdue(s, &plan) > 1
}

/// ctxman lehnt Inline-Inhalt über 1 MiB ab (Spec §4.3). Darunter bleibt Platz für
/// den Kürzungshinweis.
const MAX_INLINE_BYTES: usize = 1_048_576 - 256;

/// Preserve the existing visible truncation for oversized inline messages.
/// The add_* methods cannot return errors, so remember a failed batch until
/// reset. Rendering or saving a partial history would silently lose messages.
/// Returns the id of the first new segment; `None` if nothing was appended.
fn append_fitted(ctx: &ManagedContext, mut reqs: Vec<AppendRequest>) -> Option<ulid::Ulid> {
    for req in &mut reqs {
        if let AppendContent::Inline(content) = &mut req.content {
            let total = content.len();
            if total > MAX_INLINE_BYTES {
                let mut cut = MAX_INLINE_BYTES;
                while !content.is_char_boundary(cut) {
                    cut -= 1;
                }
                content.truncate(cut);
                content.push_str(&format!(
                    "\n[gekürzt: {cut} von {total} Bytes — der Inhalt überschritt das 1-MiB-Limit des Kontexts]"
                ));
            }
        }
    }
    let mut session = ctx.session.lock().unwrap();
    let mut error = ctx.append_error.lock().unwrap();
    if error.is_some() {
        return None;
    }
    *ctx.mirrored.lock().unwrap() = None;
    match session.append_segments(reqs) {
        Ok(outcome) => outcome.segment_ids.first().copied(),
        Err(e) => {
            *error = Some(format!("Failed to append to managed context: {e}"));
            None
        }
    }
}

impl ManagedContextConfig {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        ManagedContextConfig {
            state_dir: state_dir.into(),
            budget_tokens: 100_000,
            externalize_threshold_tokens: 2_000,
            facts_path: None,
            policy_overlay: None,
            compaction_model_label: None,
            compaction_llm: None,
        }
    }
}

/// Implementiert ctxmans `CompactionModel` über das [`Llm`]-Trait des Agenten:
/// Summarization und Fact-Extraction sind gewöhnliche `complete()`-Aufrufe.
struct LlmCompactionModel {
    llm: Arc<dyn Llm>,
    /// Where the usage of each call goes until the agent emits it, see
    /// [`ManagedContext::take_usage`].
    usage: Arc<Mutex<Vec<ModelUsage>>>,
    /// Counts every call, see
    /// [`ManagedContext::take_call_count`].
    call_count: Arc<AtomicUsize>,
}

impl CompactionModel for LlmCompactionModel {
    fn summarize(&self, request: &CompactionRequest) -> Result<CompactionResult, CtxmanError> {
        let digest: String = request
            .window
            .iter()
            .map(|w| {
                let label = w.label().unwrap_or_else(|| "[segment]".to_string());
                format!("{label} {}\n", w.content)
            })
            .collect();
        let prompt = if request.prompt_template_id == FACT_EXTRACTION_TEMPLATE_ID {
            format!(
                "Extrahiere aus dem folgenden Agenten-Verlauf DAUERHAFT wichtige Fakten \
                 (Entscheidungen, Ergebnisse, gelernte Eigenheiten des Projekts) als kurze \
                 Stichpunkte. Gibt es keine, antworte mit einem leeren Text.\n\n{digest}"
            )
        } else {
            format!("{}\n\nVerlauf:\n{digest}", crate::memory::COMPACT_PROMPT)
        };
        let (reply, usage) = crate::llm::complete_labelled(
            self.llm.as_ref(),
            &[json!({"role": "user", "content": prompt})],
            None,
        );
        // Also for a failed reply: the provider billed it.
        self.call_count.fetch_add(1, Ordering::SeqCst);
        if let Some(usage) = usage {
            record_usage(&self.usage, usage);
        }
        let reply = reply.map_err(CtxmanError::Compaction)?;
        Ok(CompactionResult {
            summary: reply.content.unwrap_or_default().trim().to_string(),
        })
    }
}

/// Keeps `usage` for [`ManagedContext::take_usage`]. Bounded like the event
/// buffer for callers that never take it; past the bound the two oldest
/// entries of one model are merged, so the total per model stays exact and only
/// the per-call split of the oldest calls is lost.
fn record_usage<T: UsageEntry>(buffer: &Mutex<Vec<T>>, usage: T) {
    let mut buffer = buffer.lock().unwrap();
    buffer.push(usage);
    if buffer.len() > MAX_ABGEHOLT {
        let pair = (0..buffer.len()).find_map(|i| {
            let same = buffer[i + 1..]
                .iter()
                .position(|u| u.same_model(&buffer[i]));
            same.map(|offset| (i, i + offset))
        });
        if let Some((oldest, next)) = pair {
            let oldest = buffer.remove(oldest);
            buffer[next].add(&oldest);
        }
    }
}

/// An entry [`record_usage`] can merge.
trait UsageEntry {
    fn same_model(&self, other: &Self) -> bool;
    fn add(&mut self, other: &Self);
}

impl UsageEntry for ModelUsage {
    fn same_model(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    fn add(&mut self, other: &Self) {
        self.1.add(&other.1);
    }
}

/// Writes promoted facts as JSONL in the `LongTermMemory` format (`{"text", "tags"}`);
/// a later session can open the same file as its `LongTermMemory`.
struct FilePromotionSink {
    path: PathBuf,
    /// Siehe [`ManagedContext::set_fact_listener`].
    listener: Arc<Mutex<Option<crate::FactListener>>>,
}

impl PromotionSink for FilePromotionSink {
    fn write(&self, fact: &PromotedFact, _sink_url: &str) -> Result<(), CtxmanError> {
        // After an error ctxman keeps the segments the fact comes from.
        crate::memory::append_fact(&self.path, &fact.fact, &fact.kind).map_err(|e| {
            CtxmanError::Promotion(format!("{} cannot be written: {e}", self.path.display()))
        })?;
        // Erst die Datei, dann der Zuhörer: sie ist der dokumentierte Ort der
        // Fakten, er eine Zugabe.
        let listener = self.listener.lock().expect("Fakten-Lock").clone();
        if let Some(listener) = listener {
            listener(&fact.fact, &fact.kind);
        }
        Ok(())
    }
}

/// Belegungs-Statistik einer Segment-Art (`system_prompt`, `tool_result`, …) für
/// die `/context`-Anzeige der Frontends, geliefert von
/// [`ManagedContext::segment_stats`].
pub struct SegmentStat {
    /// Segment-Art (offenes Vokabular, ctxman-Spec §2.2).
    pub kind: String,
    /// Anzahl lebender (live) Segmente dieser Art.
    pub count: usize,
    /// Tokens of the live segments, and of the hints that stand for the
    /// externalized ones.
    pub tokens: u64,
    /// Anzahl in den Blob Store ausgelagerter Segmente (Inhalt per
    /// `expand_context_ref` zurückholbar).
    pub externalized: usize,
    /// Anzahl lossy kompaktierter Segmente (nur Summary im Kontext).
    pub compacted: usize,
}

/// Der von ctxman verwaltete Kontext eines Agenten. `Clone` über einen geteilten
/// `Arc<Mutex<ContextSession>>`-Kern, damit das `expand_context_ref`-Tool dieselbe
/// Session sieht wie der Loop (analog zu [`crate::planning::Plan`]).
#[derive(Clone)]
pub struct ManagedContext {
    session: Arc<Mutex<ContextSession>>,
    // Always lock the session first. All clones observe the same failure.
    append_error: Arc<Mutex<Option<String>>>,
    /// [`history_key`] of the messages this context mirrors, as far as known:
    /// an append clears it until [`ManagedContext::mirrors`] is called again.
    mirrored: Arc<Mutex<Option<String>>>,
    snapshot_path: PathBuf,
    /// true ⇔ die Session wurde aus einem Snapshot fortgesetzt (dann gilt die
    /// damals eingefrorene Policy, nicht die beim Start übergebene).
    resumed: bool,
    /// Effektiver Tokenizer-Name (bei Resume der aus der Snapshot-Policy).
    tokenizer: String,
    /// Die beim Rendern abgeholten ctxman-Ereignisse, bis der Agent sie mit
    /// [`ManagedContext::take_events`] auf seinen Bus legt. Ohne diesen Puffer
    /// wären GC-Entscheidungen (Externalisierung, Compaction, Watermark) nur
    /// in `events.jsonl` zu sehen — und für Helfer ohne `state_dir` nirgends.
    abgeholt: Arc<Mutex<Vec<Value>>>,
    /// See [`ManagedContext::compaction_error`].
    compaction_error: Arc<Mutex<Option<String>>>,
    /// The segments of carrier results still in the context, see
    /// [`ManagedContext::take_left_carriers`]. Lock the session first.
    carriers: Arc<Mutex<Vec<(ulid::Ulid, CarrierId)>>>,
    /// The user messages of the current run, see [`ManagedContext::begin_run`].
    /// Lock the session first.
    run_messages: Arc<Mutex<Vec<ulid::Ulid>>>,
    /// Zusätzlicher Empfänger promoteter Fakten; geteilt mit der Senke.
    fact_listener: Arc<Mutex<Option<crate::FactListener>>>,
    /// Usage of the compaction and fact-extraction calls, until the agent
    /// emits it as `token_usage` ([`ManagedContext::take_usage`]); shared with
    /// the compaction model of every session.
    usage: Arc<Mutex<Vec<ModelUsage>>>,
    /// The number of the same calls, also of those without reported usage
    /// ([`ManagedContext::take_call_count`]); shared like `usage`.
    call_count: Arc<AtomicUsize>,
    /// Baut die Dienste einer Session — für die erste und für jede nach
    /// [`ManagedContext::reset`].
    services: ServiceFactory,
}

/// Identifies the part of `messages` that [`ManagedContext::replay`] brings into
/// a context. All of it and not only its end, so that an edit in the middle of
/// a session file is noticed too. The system prompt is left out: every start
/// sets it anew.
fn history_key(messages: &[Value]) -> String {
    let parts: Vec<String> = messages
        .iter()
        .filter(|m| !is_system_prompt(m))
        .map(Value::to_string)
        .collect();
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    crate::cli::cache_key(&parts)
}

const SNAPSHOT_FILE: &str = "snapshot.json";

/// The mark next to a snapshot: `history` is the [`history_key`] it mirrors,
/// `snapshot` the key of the snapshot's own text. The second one ties the two
/// files together: after a crash between the two writes, or a write by another
/// process or a version without marks, the mark does not vouch for the other
/// snapshot. The name is one nobody picks for a session file in the same folder.
fn mark_path(snapshot_path: &Path) -> PathBuf {
    snapshot_path.with_file_name("snapshot.history.json")
}

/// The [`history_key`] the snapshot with this `text` mirrors; `None` if unknown.
fn read_mark(snapshot_path: &Path, snapshot: &str) -> Option<String> {
    let text = std::fs::read_to_string(mark_path(snapshot_path)).ok()?;
    let mark: Value = serde_json::from_str(&text).ok()?;
    (mark["snapshot"] == crate::cli::cache_key(&[snapshot]).as_str())
        .then(|| mark["history"].as_str().map(str::to_string))
        .flatten()
}

/// `snapshot` is the text this process wrote, not the file read back: another
/// process may have replaced it.
fn write_mark(snapshot_path: &Path, snapshot: &str, history: &str) -> std::io::Result<()> {
    let mark = json!({"history": history, "snapshot": crate::cli::cache_key(&[snapshot])});
    crate::config::write_atomic(&mark_path(snapshot_path), &mark.to_string())
}

type ServiceFactory = Arc<dyn Fn() -> Result<CtxmanServices, String> + Send + Sync>;

fn render_err(e: CtxmanError) -> RenderError {
    match e {
        CtxmanError::BudgetExceeded { .. } => RenderError::OverBudget(e.to_string()),
        other => RenderError::Failed(other.to_string()),
    }
}

/// Warum ein Render nichts geliefert hat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// Auch nach Minor und Major GC liegt der Kontext über dem Budget — die
    /// GC kann gerade nichts mehr freigeben (zu viel Unverrückbares: statischer
    /// Teil, gepinnte oder zu frische Segmente). Der Kontext selbst ist
    /// unversehrt; der Aufrufer kann für diesen Schritt ausweichen.
    OverBudget(String),
    Failed(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::OverBudget(m) | RenderError::Failed(m) => f.write_str(m),
        }
    }
}

/// So viele abgeholte ctxman-Ereignisse hält [`ManagedContext`] höchstens vor.
/// Ein Agent leert den Puffer in jedem Schritt; die Grenze schützt nur Aufrufer,
/// die `messages()` benutzen, ohne je `take_events` zu rufen.
const MAX_ABGEHOLT: usize = 4096;

impl ManagedContext {
    /// Baut den verwalteten Kontext: lädt einen vorhandenen Snapshot aus
    /// `state_dir/snapshot.json` (Resume) oder legt eine frische Session mit der
    /// konfigurierten Policy an (Default + `--ctx-budget` + `--ctx-policy`-Overlay,
    /// validiert). Bei Resume bleibt die damals eingefrorene Policy aktiv
    /// (ctxman-Spec: Policy ist ein Session-Snapshot) — inklusive Tokenizer.
    pub fn new(cfg: ManagedContextConfig, llm: Arc<dyn Llm>) -> Result<Self, String> {
        // It holds the whole conversation, like the session file.
        crate::config::create_private_dir(&cfg.state_dir).map_err(|e| e.to_string())?;
        let facts = cfg
            .facts_path
            .clone()
            .unwrap_or_else(|| cfg.state_dir.join("facts.jsonl"));
        let snapshot_path = cfg.state_dir.join(SNAPSHOT_FILE);
        let resumed = snapshot_path.exists();

        // Frische Session: Policy aus Default + Overrides bauen und validieren.
        // Resume: die eingefrorene Snapshot-Policy gilt — nur der Tokenizer-Name
        // wird vorab gelesen, um den passenden Counter zu injizieren.
        let policy = if resumed {
            None
        } else {
            Some(build_policy(&cfg)?)
        };
        let tokenizer = match &policy {
            Some(p) => p.tokenizer.clone(),
            None => frozen_tokenizer(&snapshot_path),
        };
        // Compaction/Fact-Extraction: separates LLM, falls konfiguriert
        // (`--ctx-compaction-model`), sonst das Agent-LLM.
        let compaction_llm = cfg.compaction_llm.clone().unwrap_or_else(|| llm.clone());

        let fact_listener: Arc<Mutex<Option<crate::FactListener>>> = Arc::default();
        let usage: Arc<Mutex<Vec<ModelUsage>>> = Arc::default();
        let call_count: Arc<AtomicUsize> = Arc::default();
        let compaction_usage = usage.clone();
        let compaction_calls = call_count.clone();
        // Die Services gehören der Session. Eine Fabrik statt eines Werts, weil
        // `reset` eine FRISCHE Session braucht — mit denselben Diensten.
        let state_dir = cfg.state_dir.clone();
        let (listener, tokenizer_name) = (fact_listener.clone(), tokenizer.clone());
        let services: ServiceFactory = Arc::new(move || {
            // Bei Resume kann ein Legacy-/Fremd-Name im Snapshot stehen ("claude" aus
            // der alten Default-Policy) — konservativer Fallback auf die Heuristik.
            let token_counter = token_counter_for(&tokenizer_name)
                .unwrap_or_else(|| Box::new(HeuristicTokenCounter));
            // Audit-Spur (ctxman-Spec §6/G6): der Event-Puffer der Session wird nach
            // jedem Zug geleert, damit er nicht unbegrenzt wächst. Ohne dauerhafte
            // Senke wären die Ereignisse damit weg — und „Warum wusste der Agent X in
            // Zug 30 nicht mehr?" unbeantwortbar. Die JSONL-Datei liegt neben dem
            // Snapshot und wird über Sitzungen hinweg fortgeschrieben.
            let event_sink = JsonlEventSink::create(state_dir.join("events.jsonl"))
                .map_err(|e| format!("ctx-Event-Log nicht schreibbar: {e}"))?;
            Ok(CtxmanServices {
                blob_store: Box::new(FileSystemBlobStore::new(state_dir.join("blobs"))),
                token_counter,
                compaction_model: Some(Box::new(LlmCompactionModel {
                    llm: compaction_llm.clone(),
                    usage: compaction_usage.clone(),
                    call_count: compaction_calls.clone(),
                })),
                promotion_sink: Some(Box::new(FilePromotionSink {
                    path: facts.clone(),
                    listener: listener.clone(),
                })),
                event_sink: Some(Box::new(event_sink)),
                ..Default::default()
            })
        });

        let (session, mirrored) = match policy {
            None => {
                // One read for both: the mark must vouch for this very text.
                let unreadable = |e: String| format!("ctx-Snapshot nicht ladbar: {e}");
                let text = std::fs::read_to_string(&snapshot_path)
                    .map_err(|e| unreadable(e.to_string()))?;
                let snapshot =
                    serde_json::from_str(&text).map_err(|e| unreadable(e.to_string()))?;
                let session = ContextSession::from_snapshot(snapshot, services()?)
                    .map_err(|e| unreadable(e.to_string()))?;
                (session, read_mark(&snapshot_path, &text))
            }
            Some(policy) => (ContextSession::new(policy, services()?), None),
        };

        Ok(ManagedContext {
            session: Arc::new(Mutex::new(session)),
            mirrored: Arc::new(Mutex::new(mirrored)),
            snapshot_path,
            resumed,
            abgeholt: Arc::default(),
            compaction_error: Arc::default(),
            carriers: Arc::default(),
            run_messages: Arc::default(),
            append_error: Arc::default(),
            tokenizer,
            fact_listener,
            usage,
            call_count,
            services,
        })
    }

    /// Vergisst die Unterhaltung: alle Segmente weg, System-Prompt und Policy
    /// bleiben, der Snapshot wird überschrieben (`/reset`).
    ///
    /// Ohne das meldete `/reset` Vollzug, während das Modell weiter den ganzen
    /// alten Verlauf sah — gerendert wird aus diesem Kontext, nicht aus
    /// `memory` — und die Sitzung ließ sich nur durch Löschen des
    /// Zustandsverzeichnisses neu beginnen. Blobs und Ereignis-Log bleiben
    /// liegen: sie sind Audit-Spur, kein Kontext.
    pub fn reset(&self) -> Result<(), String> {
        self.clear()?;
        self.mirrors(&[]);
        self.save()
    }

    /// [`ManagedContext::reset`] in memory only.
    fn clear(&self) -> Result<(), String> {
        let system = {
            let mut s = self.session.lock().unwrap();
            let system = s
                .segments()
                .iter()
                .find(|seg| seg.kind() == "system_prompt")
                .and_then(|seg| seg.content())
                .map(str::to_string);
            let policy = s.session().policy().clone();
            *s = ContextSession::new(policy, (self.services)()?);
            *self.append_error.lock().unwrap() = None;
            system
        };
        self.abgeholt.lock().unwrap().clear();
        *self.compaction_error.lock().unwrap() = None;
        self.carriers.lock().unwrap().clear();
        self.run_messages.lock().unwrap().clear();
        if let Some(system) = system {
            self.set_system(&system)?;
        }
        Ok(())
    }

    /// Notes that this context now mirrors exactly `messages`, the history the
    /// session file stores. The next [`ManagedContext::save`] writes it down,
    /// and [`ManagedContext::replay`] compares with it after a restart.
    pub fn mirrors(&self, messages: &[Value]) {
        *self.mirrored.lock().unwrap() = Some(history_key(messages));
    }

    /// Meldet jeden promoteten Fakt zusätzlich an `listener` (Text, Art). Die
    /// Fakten-Datei bleibt, wie sie ist. Wirkungslos für Helfer-Kontexte — sie
    /// promoten nichts.
    pub fn set_fact_listener(&self, listener: crate::FactListener) {
        *self.fact_listener.lock().expect("Fakten-Lock") = Some(listener);
    }

    /// Verwalteter Kontext OHNE Persistenz — für HELFER (Sub-Agenten `task`,
    /// Schwarm-Mitglieder).
    ///
    /// Ein Helfer lebt genau einen Auftrag lang und resumt nie: ein Snapshot wäre
    /// reine Schreiblast, und ein GEMEINSAMES `state_dir` wäre ein
    /// Korrektheitsfehler — parallel laufende Helfer überschrieben sich
    /// gegenseitig `snapshot.json`. Deshalb Blobs im Speicher, kein Snapshot,
    /// keine Fact-Promotion (die gehört zur Sitzung des Nutzers, nicht zu einem
    /// Wegwerf-Helfer).
    ///
    /// Was bleibt, ist das Einzige, was ein Helfer braucht: die
    /// Watermark-getriebene GC samt verlustfreier Externalisierung großer
    /// Tool-Ergebnisse — genau das, was seine Anfragen klein hält.
    pub fn ephemeral(budget_tokens: u32, llm: Arc<dyn Llm>) -> Result<Self, String> {
        let cfg = ManagedContextConfig {
            budget_tokens,
            ..ManagedContextConfig::new(PathBuf::new())
        };
        Self::ephemeral_with(cfg, llm)
    }

    /// [`ManagedContext::ephemeral`] with a policy overlay or a separate
    /// compaction model. Nothing is written, so `state_dir` and `facts_path`
    /// have no effect.
    pub fn ephemeral_with(cfg: ManagedContextConfig, llm: Arc<dyn Llm>) -> Result<Self, String> {
        let llm = cfg.compaction_llm.clone().unwrap_or(llm);
        let policy = build_policy(&cfg)?;
        let tokenizer = policy.tokenizer.clone();
        let tokenizer_name = tokenizer.clone();
        let usage: Arc<Mutex<Vec<ModelUsage>>> = Arc::default();
        let call_count: Arc<AtomicUsize> = Arc::default();
        let compaction_usage = usage.clone();
        let compaction_calls = call_count.clone();
        let services: ServiceFactory = Arc::new(move || {
            Ok(CtxmanServices {
                blob_store: Box::new(InMemoryBlobStore::new()),
                token_counter: token_counter_for(&tokenizer_name)
                    .unwrap_or_else(|| Box::new(HeuristicTokenCounter)),
                compaction_model: Some(Box::new(LlmCompactionModel {
                    llm: llm.clone(),
                    usage: compaction_usage.clone(),
                    call_count: compaction_calls.clone(),
                })),
                promotion_sink: None,
                ..Default::default()
            })
        });
        Ok(ManagedContext {
            session: Arc::new(Mutex::new(ContextSession::new(policy, services()?))),
            // Leer = nicht persistent; `save` ist dann ein No-op.
            snapshot_path: PathBuf::new(),
            fact_listener: Arc::default(),
            usage,
            call_count,
            services,
            resumed: false,
            tokenizer,
            abgeholt: Arc::default(),
            compaction_error: Arc::default(),
            carriers: Arc::default(),
            run_messages: Arc::default(),
            append_error: Arc::default(),
            mirrored: Arc::default(),
        })
    }

    /// Removes the snapshot in `state_dir`, so that the next
    /// [`ManagedContext::new`] starts fresh, with the policy of that start. For
    /// the state of a session whose file is gone. Blobs, facts and the event
    /// log stay, as with [`ManagedContext::reset`].
    pub fn discard_snapshot(state_dir: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(state_dir.join(SNAPSHOT_FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// true ⇔ aus einem Snapshot fortgesetzt — die Frontends weisen dann darauf
    /// hin, dass `--ctx-policy`/`--ctx-budget` erst eine NEUE Session betreffen.
    pub fn resumed(&self) -> bool {
        self.resumed
    }

    /// Effektiver Tokenizer-Name ("heuristic", "o200k", "cl100k").
    pub fn tokenizer(&self) -> &str {
        &self.tokenizer
    }

    /// Lebensdauer eines `tool_result` in Zügen nach der AKTIVEN Policy (`None`
    /// = unbegrenzt oder kein Eintrag). Bei Resume ist das die eingefrorene
    /// Policy des Snapshots, nicht die beim Start gebaute — deshalb wird sie
    /// hier aus der Session gelesen statt aus der Konfiguration.
    pub fn policy_tool_result_ttl(&self) -> Option<u32> {
        let s = self.session.lock().ok()?;
        s.session().policy().kinds.get("tool_result")?.ttl_turns
    }

    /// Setzt die Static-Region auf den System-Prompt. No-op, wenn er unverändert ist
    /// (jeder Epoch-Bump invalidiert Provider-Prompt-Caches — nur bewusst auslösen).
    pub fn set_system(&self, system: &str) -> Result<(), String> {
        let mut s = self.session.lock().unwrap();
        let current: Option<&str> = s
            .segments()
            .iter()
            .find(|seg| seg.kind() == "system_prompt")
            .and_then(|seg| seg.content());
        if current == Some(system) {
            return Ok(());
        }
        s.bump_static_epoch(vec![StaticSegmentSpec {
            kind: "system_prompt".to_string(),
            role: Some(Role::System),
            content: system.to_string(),
            source: Some("agentkit".to_string()),
        }])
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// A new run starts: the user messages from now on do not expire until the
    /// next run starts. Otherwise a run with more model calls than the TTL of a
    /// `user_msg` (40) would lose its own task, without a summary. Those of
    /// earlier runs expire like the answers to them, so that no finished task
    /// stands there without its answer.
    pub fn begin_run(&self) {
        let _session = self.session.lock().unwrap();
        self.run_messages.lock().unwrap().clear();
    }

    /// Hängt die User-Nachricht (den Auftrag) an.
    pub fn add_user(&self, text: &str) {
        let message = append_fitted(
            self,
            vec![AppendRequest::inline("user_msg", Some(Role::User), text)],
        );
        self.run_messages.lock().unwrap().extend(message);
    }

    /// Hängt die Assistant-Antwort an: Text als `assistant_msg`, jeden Tool-Call als
    /// `tool_call`-Segment (Unit-Pairing über die `tool_call_id`).
    pub fn add_assistant(&self, content: Option<&str>, tool_calls: &[Value]) {
        let mut reqs: Vec<AppendRequest> = Vec::new();
        if let Some(text) = content {
            if !text.is_empty() {
                reqs.push(AppendRequest::inline(
                    "assistant_msg",
                    Some(Role::Assistant),
                    text,
                ));
            }
        }
        for tc in tool_calls {
            let id = tc["id"].as_str().unwrap_or("").to_string();
            let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
            let args = tc["function"]["arguments"].as_str().unwrap_or("{}");
            reqs.push(AppendRequest {
                tool_call_id: Some(id),
                source: Some(name),
                ..AppendRequest::inline("tool_call", Some(Role::Assistant), args)
            });
        }
        if reqs.is_empty() {
            return;
        }
        append_fitted(self, reqs);
    }

    /// The IDs of all tool calls it holds.
    pub(crate) fn call_ids(&self) -> Vec<String> {
        let session = self.session.lock().unwrap();
        let ids = session.segments().iter().filter_map(|s| s.tool_call_id());
        ids.map(str::to_string).collect()
    }

    /// Spielt einen bereits vorhandenen Verlauf (Provider-Messages, wie ihn
    /// [`crate::ShortTermMemory`] hält) in die Session ein.
    ///
    /// Gedacht für `--session` **zusammen mit** einem frischen `--ctx`: ohne
    /// das begänne der verwaltete Kontext bei null, obwohl der Spiegel den
    /// geladenen Verlauf trägt — das Modell hätte die Sitzung vergessen.
    ///
    /// A session resumed from a snapshot already has the history if the
    /// snapshot mirrors exactly `messages`; then nothing happens. Otherwise the
    /// session file has moved on without it (a run without context management,
    /// an edited file, a crash between the two writes, a snapshot of a version
    /// that did not note this) and the context is rebuilt from `messages`.
    ///
    /// Der System-Prompt bleibt außen vor — den setzt `set_system` als
    /// Static-Region, nicht als Segment.
    pub fn replay(&self, messages: &[Value]) {
        if !self.resumed {
            self.replay_all(messages);
            return;
        }
        if *self.mirrored.lock().unwrap() == Some(history_key(messages)) {
            return;
        }
        // Without a cleared context the model would see the stale history: let
        // the next render report it. A failed save is no reason to stop; the
        // context itself is right, and the next run saves again.
        if let Err(e) = self.clear() {
            *self.append_error.lock().unwrap() =
                Some(format!("Failed to rebuild the managed context: {e}"));
            return;
        }
        self.replay_all(messages);
        self.mirrors(messages);
        let _ = self.save();
    }

    /// Ersetzt den ganzen Kontext durch `messages` — der Weg, auf dem ein
    /// gekürzter Verlauf (`/rewind`, `/fork`) beim Modell ankommt.
    ///
    /// ctxman hat keine Kürzungs-API. Was hier geschieht, ist deshalb ein
    /// Neuaufbau: zurücksetzen, den verbliebenen Verlauf einspielen, sichern.
    /// Dabei geht verloren, was die GC am alten Kontext schon getan hatte
    /// (Auslagerungen, Zusammenfassungen) — der neue hält den Verlauf wieder
    /// im Wortlaut und wird beim nächsten Render nach Bedarf bewirtschaftet.
    pub fn rebuild_from(&self, messages: &[Value]) -> Result<(), String> {
        self.clear()?;
        self.replay_all(messages);
        self.mirrors(messages);
        self.save()
    }

    fn replay_all(&self, messages: &[Value]) {
        // tool_call_id -> Tool-Name: die `tool`-Messages tragen den Namen nicht,
        // das Kind-Mapping in add_tool_result braucht ihn aber.
        let mut namen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for m in messages {
            match m.get("role").and_then(Value::as_str).unwrap_or("") {
                "user" => self.add_user(m["content"].as_str().unwrap_or("")),
                "assistant" => {
                    let calls: Vec<Value> = m
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for tc in &calls {
                        if let (Some(id), Some(name)) =
                            (tc["id"].as_str(), tc["function"]["name"].as_str())
                        {
                            namen.insert(id.to_string(), name.to_string());
                        }
                    }
                    self.add_assistant(m["content"].as_str().filter(|s| !s.is_empty()), &calls);
                }
                "tool" => {
                    let id = m["tool_call_id"].as_str().unwrap_or("");
                    let name = namen.get(id).map(String::as_str).unwrap_or("");
                    self.add_tool_result(id, name, m["content"].as_str().unwrap_or(""));
                }
                // The summary of an unmanaged compaction: all that is left of
                // the turns before it. Same kind and role as ctxman's own.
                "system" if !is_system_prompt(m) => {
                    append_fitted(
                        self,
                        vec![AppendRequest::inline(
                            "compaction_summary",
                            Some(Role::User),
                            m["content"].as_str().unwrap_or(""),
                        )],
                    );
                }
                _ => {}
            }
        }
    }

    /// Appends the result paired with the `tool_call` of the same ID.
    ///
    /// Long successful `read_skill` and `task` results get a separate segment
    /// with its own lifetime and a small paired `tool_result` (invariant I5).
    /// Never split MCP resources this way. The extra segment has the user
    /// role, which would give external content the authority of a user turn.
    pub fn add_tool_result(&self, tool_call_id: &str, tool_name: &str, content: &str) {
        self.add_tracked_result(tool_call_id, tool_name, content, None);
    }

    /// [`ManagedContext::add_tool_result`] for a result that may be a carrier:
    /// [`ManagedContext::take_left_carriers`] then reports when it is gone.
    pub(crate) fn add_tracked_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
        carrier: Option<CarrierId>,
    ) {
        let split =
            if content.chars().count() >= SPLIT_KIND_MIN_CHARS && !content.starts_with("ERROR") {
                match tool_name {
                    "read_skill" => Some(("skill_content", true, "skill")),
                    "task" => Some(("task", false, "subagent")),
                    _ => None,
                }
            } else {
                None
            };

        let mut reqs: Vec<AppendRequest> = Vec::new();
        match split {
            None => reqs.push(AppendRequest {
                tool_call_id: Some(tool_call_id.to_string()),
                source: Some(tool_name.to_string()),
                ..AppendRequest::inline("tool_result", Some(Role::Tool), content)
            }),
            Some((kind, refetchable, origin)) => {
                reqs.push(AppendRequest {
                    tool_call_id: Some(tool_call_id.to_string()),
                    source: Some(tool_name.to_string()),
                    ..AppendRequest::inline(
                        "tool_result",
                        Some(Role::Tool),
                        &format!(
                            "[Inhalt folgt als eigenes Kontext-Segment (kind '{kind}') in der \
                             nächsten Nachricht]"
                        ),
                    )
                });
                reqs.push(AppendRequest {
                    source: Some(tool_name.to_string()),
                    refetchable,
                    origin: Some(origin.to_string()),
                    ..AppendRequest::inline(
                        kind,
                        Some(Role::User),
                        &format!("[{kind} — Ergebnis von '{tool_name}']\n{content}"),
                    )
                });
            }
        }
        let segment = append_fitted(self, reqs);
        if let (Some(segment), Some(carrier)) = (segment, carrier) {
            self.carriers.lock().unwrap().push((segment, carrier));
        }
    }

    /// The carriers whose result the model no longer sees in full, whatever the
    /// reason (externalized, evicted, compacted). Each is reported once and
    /// then forgotten, so the list never outgrows the carriers in the context.
    pub(crate) fn take_left_carriers(&self) -> Vec<CarrierId> {
        let s = self.session.lock().unwrap();
        let mut carriers = self.carriers.lock().unwrap();
        if carriers.is_empty() {
            return Vec::new();
        }
        let live: HashSet<ulid::Ulid> = s
            .segments()
            .iter()
            .filter(|seg| seg.state() == SegmentState::Live)
            .map(|seg| seg.id())
            .collect();
        let mut left = Vec::new();
        carriers.retain(|(segment, carrier)| {
            let visible = live.contains(segment);
            if !visible {
                left.push(*carrier);
            }
            visible
        });
        left
    }

    /// Renders the provider messages for the next model call (OpenAI format)
    /// and runs the watermark actions: soft ⇒ Minor GC (TTL evictions batched,
    /// see [`TTL_EVICTION_BATCH_TURNS`]), hard ⇒ Major GC (Minor as fallback),
    /// over budget ⇒ GC and a second attempt. Orphaned `tool_call`s (e.g. after
    /// a cancel in the middle of a run) are closed with a placeholder result
    /// instead of failing the render.
    pub fn messages(&self) -> Result<Vec<Value>, String> {
        self.render().map_err(|e| e.to_string())
    }

    /// Wie [`ManagedContext::messages`], sagt aber, WARUM nichts kam — damit
    /// der Agent bei [`RenderError::OverBudget`] ausweichen kann, statt den
    /// Lauf zu beenden.
    pub fn render(&self) -> Result<Vec<Value>, RenderError> {
        let mut s = self.session.lock().unwrap();
        if let Some(error) = self.append_error.lock().unwrap().as_ref() {
            return Err(RenderError::Failed(error.clone()));
        }
        // Fails only for a message a Major GC has summarized.
        let mut messages = self.run_messages.lock().unwrap();
        messages.retain(|id| s.mark_referenced(*id).is_ok());
        drop(messages);
        let opts = |advance: bool| RenderOptions {
            provider: "openai".to_string(),
            scope: RenderScope::Path,
            turn_advance: advance,
        };

        let mut out = match s.render(opts(true)) {
            Ok(o) => o,
            Err(CtxmanError::IncompleteUnits { open_tool_call_ids }) => {
                let heal: Vec<AppendRequest> = open_tool_call_ids
                    .iter()
                    .map(|id| AppendRequest {
                        tool_call_id: Some(id.clone()),
                        ..AppendRequest::inline(
                            "tool_result",
                            Some(Role::Tool),
                            "(abgebrochen — kein Ergebnis geliefert)",
                        )
                    })
                    .collect();
                s.append_segments(heal).map_err(render_err)?;
                s.render(opts(true)).map_err(render_err)?
            }
            Err(CtxmanError::BudgetExceeded { .. }) => {
                // Notfall über der Emergency-Schwelle: gestaffelt — erst verlustfrei
                // externalisieren (Minor), nur wenn das nicht reicht lossy kompaktieren
                // (Major). Ein unbedingter Major GC würde hier sonst frisch Relevantes
                // wegfassen, obwohl die Externalisierung schon genügt hätte.
                self.collect(&mut s, GcLevel::Minor);
                match s.render(opts(true)) {
                    Ok(o) => o,
                    Err(CtxmanError::BudgetExceeded { .. }) => {
                        self.collect(&mut s, GcLevel::Major);
                        s.render(opts(true)).map_err(render_err)?
                    }
                    Err(e) => return Err(render_err(e)),
                }
            }
            Err(e) => return Err(render_err(e)),
        };

        // ctxman empfiehlt für `emergency` keinen GC (dort läuft nur die synchrone
        // Eviction). Ohne diese Zeile bliebe der Kontext zwischen 95 % und 100 % des
        // Budgets unbewirtschaftet, bis der Render mit `BudgetExceeded` scheitert.
        let gc = match out.watermark {
            WatermarkLevel::Emergency => Some(GcLevel::Major),
            _ => out.recommended_gc,
        };
        match gc {
            Some(GcLevel::Minor) => {
                if soft_minor_gc_due(&s, out.tokens_total) && self.collect(&mut s, GcLevel::Minor) {
                    out = s.render(opts(false)).map_err(render_err)?;
                }
            }
            Some(GcLevel::Major) => {
                // Batching at Soft may have left expired segments behind. Evict
                // them first: if that alone brings the context back below
                // Hard, the lossy Major GC is not needed. Emergency is left as
                // it was.
                let mut major_due = true;
                if out.watermark == WatermarkLevel::Hard
                    && deferred_ttl_evictions(&s)
                    && self.collect(&mut s, GcLevel::Minor)
                {
                    out = s.render(opts(false)).map_err(render_err)?;
                    major_due = out.watermark >= WatermarkLevel::Hard;
                }
                if major_due && self.major_then_minor(&mut s) {
                    out = s.render(opts(false)).map_err(render_err)?;
                }
            }
            None => {}
        }

        // Event-Puffer leeren (Outbox-Semantik) — sonst wächst er unbegrenzt. Die
        // Ereignisse sind damit nicht verloren: der `JsonlEventSink` hat sie beim
        // Entstehen bereits nach `events.jsonl` geschrieben (Spec §6), und der
        // Agent legt sie über `take_events` auf seinen Bus.
        self.vormerken(s.drain_events());

        let messages = out.request_fragment["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(messages)
    }

    /// Kompaktiert auf Kommando (`/compact`), statt auf das Erreichen der
    /// Watermark zu warten. Führt exakt dieselbe GC-Folge aus wie der
    /// automatische Pfad in [`ManagedContext::messages`] — dieselbe Funktion,
    /// nicht bloß dieselbe Reihenfolge. `true`, wenn sich etwas bewegt hat.
    pub fn compact_now(&self) -> bool {
        let mut s = self.session.lock().unwrap();
        *self.compaction_error.lock().unwrap() = None;
        let bewegt = self.major_then_minor(&mut s);
        self.vormerken(s.drain_events());
        bewegt
    }

    /// Why the last [`ManagedContext::compact_now`] could not do all of its
    /// work, or a compaction since then. `None` if nothing failed.
    pub fn compaction_error(&self) -> Option<String> {
        self.compaction_error.lock().unwrap().clone()
    }

    /// Der volle GC-Durchgang: erst Major (Fakten-Promotion + verlustbehaftete
    /// Compaction, braucht das LLM), danach Minor (verlustfreie Externalisierung) —
    /// scheitert der Major, hilft der Minor immer noch. `true`, wenn einer von
    /// beiden etwas bewegt hat.
    ///
    /// Eine Funktion für beide Auslöser (Watermark in [`ManagedContext::messages`]
    /// und `/compact` über [`ManagedContext::compact_now`]), damit die Reihenfolge
    /// nicht an zwei Stellen gepflegt werden muss.
    fn major_then_minor(&self, s: &mut ContextSession) -> bool {
        let major = self.collect(s, GcLevel::Major);
        let minor = self.collect(s, GcLevel::Minor);
        major || minor
    }

    /// Runs one GC; `true` if it moved something. A failure does not stop the
    /// agent, but it must not vanish: the context keeps growing, and at Hard
    /// every step pays for another failing call. It becomes an event
    /// `compaction_failed` next to those of ctxman.
    fn collect(&self, s: &mut ContextSession, level: GcLevel) -> bool {
        let (name, result) = match level {
            GcLevel::Minor => ("minor", s.run_minor_gc().map(|r| !r.is_empty())),
            // Nicht `.is_ok()`: ein No-op-Plan (< 2 Units im Fenster) liefert
            // ebenfalls `Ok`, nur mit leerem Report. Für „hat sich etwas
            // bewegt?" zählen die Felder — sonst meldete `/compact` auch dann
            // Erfolg, wenn nichts geschah.
            GcLevel::Major => (
                "major",
                s.run_major_gc()
                    .map(|r| r.summary_segment_id.is_some() || r.fact_promoted),
            ),
        };
        result.unwrap_or_else(|e| {
            let error = crate::one_line(&e.to_string(), 300);
            // Those before it go first: on overflow the oldest are dropped.
            self.vormerken(s.drain_events());
            self.abgeholt.lock().unwrap().push(serde_json::json!({
                "event_type": "compaction_failed",
                "payload": {"level": name, "error": error},
            }));
            *self.compaction_error.lock().unwrap() = Some(error);
            false
        })
    }

    /// Legt abgeholte Ereignisse für [`ManagedContext::take_events`] zurück —
    /// bei Überlauf auf Kosten der ältesten.
    fn vormerken(&self, events: Vec<ctxman::events::Event>) {
        let mut puffer = self.abgeholt.lock().unwrap();
        puffer.extend(events.iter().filter_map(|e| serde_json::to_value(e).ok()));
        let zuviel = puffer.len().saturating_sub(MAX_ABGEHOLT);
        puffer.drain(..zuviel);
    }

    /// Die seit dem letzten Aufruf abgeholten ctxman-Ereignisse (Spec §6:
    /// `segment_appended`, `segment_externalized`, `compaction_completed`,
    /// `watermark_crossed`, `render_served`, …) als JSON — entnimmt sie. Next
    /// to them `compaction_failed` (`level`, `error`), which agentkit adds.
    pub fn take_events(&self) -> Vec<Value> {
        std::mem::take(&mut *self.abgeholt.lock().unwrap())
    }

    /// The usage of the compaction and fact-extraction calls since the last
    /// call, one entry per model call that reported usage; takes it. The agent
    /// emits each as a `token_usage` event, like the usage of a stream; the
    /// event also names the model (see [`crate::AgentEvent::model`]).
    pub fn take_usage(&self) -> Vec<Usage> {
        let usage = self.take_model_usage();
        usage.into_iter().map(|(_, usage)| usage).collect()
    }

    /// [`ManagedContext::take_usage`] with the label each call had.
    pub(crate) fn take_model_usage(&self) -> Vec<ModelUsage> {
        std::mem::take(&mut *self.usage.lock().unwrap())
    }

    /// The number of compaction and fact-extraction calls since the last
    /// call; resets it. Counts what [`ManagedContext::take_usage`] cannot: a
    /// call without reported usage, and one whose usage was merged into
    /// another entry of the bounded buffer. The agent emits each call as a
    /// `model_call` record ([`crate::MODEL_CALL`]).
    pub fn take_call_count(&self) -> usize {
        self.call_count.swap(0, Ordering::SeqCst)
    }

    /// Jedes Segment einzeln, in Render-Reihenfolge, plus Policy-Eckdaten —
    /// die Datenbasis der Speicherkarte im Betrachter (agentkit-viz).
    ///
    /// Anders als [`ManagedContext::segment_stats`] gehen auch evictete
    /// Segmente mit: gerade sie zeigen, was der GC entfernt hat. Der Inhalt
    /// geht nur als Anriss mit (`preview`); bei ausgelagerten und kompaktierten
    /// Segmenten ist es die Zusammenfassung, denn genau die steht im Kontext.
    pub fn segment_details(&self) -> Value {
        /// So viele Zeichen Inhalt bekommt ein Segment mit.
        const ANRISS: usize = 200;
        let s = self.session.lock().unwrap();
        let policy = s.session().policy();
        let segments: Vec<Value> = s
            .segments()
            .iter()
            .map(|seg| {
                let text = seg.content().or(seg.summary()).unwrap_or("");
                json!({
                    "id": seg.id().to_string(),
                    "kind": seg.kind(),
                    "state": seg.state(),
                    "region": seg.region(),
                    "role": seg.role(),
                    "tokens": seg.tokens(),
                    "seq": seg.seq(),
                    "pinned": seg.pinned(),
                    "tool_call_id": seg.tool_call_id(),
                    "created_turn": seg.created_turn(),
                    "preview": text.chars().take(ANRISS).collect::<String>(),
                })
            })
            .collect();
        json!({
            "budget": policy.budget_tokens,
            "watermarks": policy.watermarks,
            "externalize_threshold_tokens": policy.externalize_threshold_tokens,
            "turn": s.session().current_turn(),
            "segments": segments,
        })
    }

    /// Aktueller Token-Stand laut ctxman (Summe der render-eligiblen Segmente).
    pub fn tokens_total(&self) -> i64 {
        let mut s = self.session.lock().unwrap();
        s.render(RenderOptions {
            provider: "openai".to_string(),
            scope: RenderScope::Path,
            turn_advance: false,
        })
        .map(|o| o.tokens_total)
        .unwrap_or(0)
    }

    /// Belegung pro Segment-Art plus Token-Budget der Session-Policy — die
    /// Datenbasis der `/context`-Anzeige. The token sum holds what ctxman counts
    /// for its watermarks: live segments, and for externalized ones the hint that
    /// stays in the context. Compacted segments cost nothing themselves (their
    /// summary is a segment of its own); evictete Segmente fehlen ganz. Die
    /// Reihenfolge ist die des ersten Auftretens (Static zuerst — also der
    /// System-Prompt vorn).
    pub fn segment_stats(&self) -> (Vec<SegmentStat>, u32) {
        let s = self.session.lock().unwrap();
        let mut stats: Vec<SegmentStat> = Vec::new();
        for seg in s.segments() {
            let state = seg.state();
            if state == SegmentState::Evicted {
                continue;
            }
            let entry = match stats.iter_mut().find(|st| st.kind == seg.kind()) {
                Some(e) => e,
                None => {
                    stats.push(SegmentStat {
                        kind: seg.kind().to_string(),
                        count: 0,
                        tokens: 0,
                        externalized: 0,
                        compacted: 0,
                    });
                    stats.last_mut().unwrap()
                }
            };
            match state {
                SegmentState::Live => {
                    entry.count += 1;
                    entry.tokens += u64::from(seg.tokens());
                }
                SegmentState::Externalized => {
                    entry.externalized += 1;
                    entry.tokens += u64::from(seg.tokens());
                }
                SegmentState::Compacted => entry.compacted += 1,
                SegmentState::Evicted => unreachable!(),
            }
        }
        let budget = s.session().policy().budget_tokens;
        (stats, budget)
    }

    /// Reads an externalized segment and returns soft errors (`ERROR: …`). At most
    /// 1 MiB, including a notice where the text goes on. The caller adds the text
    /// to the context.
    /// The registered tool uses smaller pages so it can also reveal the tail.
    pub fn expand(&self, segment_id: &str) -> String {
        self.expand_at(segment_id, 0, MAX_INLINE_BYTES - 128)
    }

    fn expand_at(&self, segment_id: &str, offset: usize, max_bytes: usize) -> String {
        let Ok(id) = segment_id.trim().parse::<ulid::Ulid>() else {
            return format!("ERROR: invalid segment_id: {segment_id}");
        };
        let mut s = self.session.lock().unwrap();
        // Only read: the agent appends the tool result. A segment of its own
        // would give external content the authority of a user turn.
        match s.read_ref_page(id, offset, max_bytes) {
            Ok(page) => match page.next {
                None => page.content,
                Some(next) => format!(
                    "{}\n[Continue with expand_context_ref(segment_id=\"{id}\", offset={next})]",
                    page.content
                ),
            },
            Err(CtxmanError::RefGone { summary, .. }) => format!(
                "ERROR: content no longer available (evicted or compacted). \
                 Remaining summary: {}",
                summary.unwrap_or_else(|| "(none)".to_string())
            ),
            Err(e) => format!("ERROR: {e}"),
        }
    }

    /// Register `expand_context_ref` with an optional UTF-8 byte offset.
    pub fn register_tool(&self, registry: &mut ToolRegistry) {
        let me = self.clone();
        registry.add(
            "expand_context_ref",
            "Read an externalized context segment. Use the segment_id from the reference \
             and the offset from the continuation notice to read further pages.",
            json!({
                "type": "object",
                "properties": {
                    "segment_id": {"type": "string"},
                    "offset": {"type": "integer", "minimum": 0, "description": "UTF-8 byte index"}
                },
                "required": ["segment_id"]
            }),
            move |args: Value| {
                let sid = args.get("segment_id").and_then(Value::as_str).unwrap_or("");
                let offset = match args.get("offset") {
                    None => 0,
                    Some(v) => match v.as_u64().and_then(|n| usize::try_from(n).ok()) {
                        Some(n) => n,
                        None => return Ok("ERROR: offset must be a non-negative integer".into()),
                    },
                };
                // The page and the cursor have to fit the agent's own limit.
                Ok(me.expand_at(sid, offset, crate::memory::TRUNCATE_LIMIT - 128))
            },
        );
    }

    /// Disable automatic snapshot writes on this handle. Call the returned
    /// function once to persist the shared session, or drop it to leave the
    /// previous snapshot untouched. Other handles keep their own save paths.
    /// This lets a one-shot caller validate a result before committing a turn.
    pub fn defer_snapshot(&mut self) -> impl FnOnce() -> Result<(), String> + 'static {
        let writer = self.clone();
        self.snapshot_path.clear();
        move || writer.save()
    }

    /// Persistiert den kompletten Kontext als Snapshot (Resume beim nächsten Start).
    ///
    /// No-op für einen [`ephemeral`](Self::ephemeral)-Kontext: der hat kein
    /// Zustandsverzeichnis. `drive()` ruft `save` nach JEDEM Lauf — ohne diesen
    /// Zweig schriebe jeder Helfer-Turn eine `snapshot.json` ins aktuelle
    /// Verzeichnis.
    pub fn save(&self) -> Result<(), String> {
        let s = self.session.lock().unwrap();
        if let Some(error) = self.append_error.lock().unwrap().as_ref() {
            return Err(error.clone());
        }
        if self.snapshot_path.as_os_str().is_empty() {
            return Ok(());
        }
        // The start of another session sweeps the state of sessions without a
        // file (`sweep_context_dirs`), and this one may not have had its first
        // turn at that time.
        if let Some(dir) = self.snapshot_path.parent() {
            crate::config::create_private_dir(dir).map_err(|e| e.to_string())?;
        }
        s.save_to_file(&self.snapshot_path)
            .map_err(|e| e.to_string())?;
        match self.mirrored.lock().unwrap().as_deref() {
            Some(history) => {
                // The same text `save_to_file` wrote: the session is locked, and
                // a snapshot serializes the same way every time.
                let text =
                    serde_json::to_string_pretty(&s.snapshot()).map_err(|e| e.to_string())?;
                write_mark(&self.snapshot_path, &text, history).map_err(|e| e.to_string())
            }
            None => Ok(()),
        }
    }
}

// ------------------------------------------------------------- Policy-Aufbau

/// Baut die Policy einer FRISCHEN Session: Spec-Default + agentkit-Overrides
/// (Budget, Threshold, ehrliche Metadaten) + optionales `--ctx-policy`-Overlay,
/// anschließend validiert. Die irreführenden Beispielwerte der Spec-Default-Policy
/// ("claude"-Tokenizer, "claude-haiku"-Compaction-Modell) werden hier durch die
/// tatsächliche Verdrahtung ersetzt.
fn build_policy(cfg: &ManagedContextConfig) -> Result<PolicyConfig, String> {
    let mut policy = PolicyConfig::default_policy();
    policy.budget_tokens = cfg.budget_tokens.max(1_000);
    policy.externalize_threshold_tokens = cfg.externalize_threshold_tokens.max(100);
    policy.tokenizer = DEFAULT_TOKENIZER.to_string();
    // Die Spec-Default-Policy gibt `tool_result` zwei Züge. Für einen Coding-Agenten
    // ist das zu kurz: er liest eine Datei, arbeitet ein paar Züge daran — und der
    // Inhalt ist weg, also liest er sie noch einmal.
    //
    // Gemessen im SWE-bench-Lauf ctxfix-25: 280 wiederholte `read_file`-Aufrufe auf
    // dieselbe Datei desselben Agenten, 56 % davon mit einem Abstand jenseits der
    // TTL. Ein Explorer las dieselben vier Dateien je viermal; von seinen 649 KiB
    // Kontext waren 567 KiB Dubletten.
    //
    // Zwölf Züge decken die beobachteten Abstände ab (Median 3, Mittel 4,8). Teurer
    // wird der Kontext dadurch nicht: `tool_result` ist externalisierbar, große
    // Ergebnisse wandern also weiter in den Blob Store und bleiben als Ref-Hinweis
    // erreichbar — statt ganz zu verschwinden und neu gelesen zu werden.
    // Überschreibbar bleibt es über `--ctx-policy`.
    if let Some(k) = policy.kinds.get_mut("tool_result") {
        k.ttl_turns = Some(TOOL_RESULT_TTL);
    }
    policy.compaction.model = cfg
        .compaction_model_label
        .clone()
        .unwrap_or_else(|| "agent-llm".to_string());
    // Die Senke ist eine lokale Datei — der Webhook-Platzhalter der Default-Policy
    // wäre irreführend im Snapshot.
    policy.promotion.sink.sink_type = "file".to_string();
    policy.promotion.sink.url = None;

    if let Some(overlay) = &cfg.policy_overlay {
        policy = merge_policy_overlay(policy, overlay)?;
    }
    validate_policy(&policy)?;
    Ok(policy)
}

/// Merged ein partielles JSON-Overlay über die Policy: Objekte rekursiv, alles
/// andere ersetzt. Unbekannte Feldnamen sind Fehler (Tippfehler dürfen nicht
/// still verpuffen); die `kinds`-Map ist offenes Vokabular — neue Kinds erlaubt.
fn merge_policy_overlay(policy: PolicyConfig, overlay: &Value) -> Result<PolicyConfig, String> {
    let Some(obj) = overlay.as_object() else {
        return Err("--ctx-policy: ein JSON-Objekt wird erwartet".to_string());
    };
    check_overlay_keys(obj)?;
    let mut base = serde_json::to_value(&policy).map_err(|e| e.to_string())?;
    deep_merge(&mut base, overlay);
    serde_json::from_value(base)
        .map_err(|e| format!("--ctx-policy passt nicht zum Policy-Schema: {e}"))
}

/// Rekursiver JSON-Merge: Objekt über Objekt feldweise, sonst ersetzt der
/// Overlay-Wert den Basis-Wert.
fn deep_merge(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(slot) => deep_merge(slot, v),
                    None => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (slot, v) => *slot = v.clone(),
    }
}

/// Prüft die Overlay-Feldnamen gegen das Policy-Schema (Spec §5/§7.1). `kinds`
/// selbst ist offen (beliebige Kind-Namen), aber die Felder JE Kind sind fix.
fn check_overlay_keys(obj: &serde_json::Map<String, Value>) -> Result<(), String> {
    const TOP: [&str; 9] = [
        "budget_tokens",
        "watermarks",
        "externalize_threshold_tokens",
        "tokenizer",
        "kinds",
        "compaction",
        "promotion",
        "retention",
        "on_tool_removed",
    ];
    let check =
        |keys: &serde_json::Map<String, Value>, allowed: &[&str], wo: &str| -> Result<(), String> {
            for k in keys.keys() {
                if !allowed.contains(&k.as_str()) {
                    return Err(format!(
                        "--ctx-policy: unbekanntes Feld '{k}' in {wo} (erlaubt: {})",
                        allowed.join(", ")
                    ));
                }
            }
            Ok(())
        };
    check(obj, &TOP, "der Policy")?;
    if let Some(w) = obj.get("watermarks").and_then(Value::as_object) {
        check(w, &["soft", "hard", "emergency"], "watermarks")?;
    }
    if let Some(c) = obj.get("compaction").and_then(Value::as_object) {
        check(
            c,
            &["model", "prompt_template_id", "max_share"],
            "compaction",
        )?;
    }
    if let Some(kinds) = obj.get("kinds").and_then(Value::as_object) {
        for (kind, v) in kinds {
            // As a list, the format would take the fields by position.
            if v.is_array() {
                return Err(format!("--ctx-policy: kinds.{kind} must be a JSON object"));
            }
            if let Some(kp) = v.as_object() {
                // Known to the policy format, but nothing reads them.
                for key in ["refetchable", "promote"] {
                    if kp.contains_key(key) {
                        return Err(format!(
                            "--ctx-policy: kinds.{kind}.{key} has no effect, leave it out \
                             ('refetchable' belongs to a single segment, facts are promoted \
                             from every kind)"
                        ));
                    }
                }
                check(kp, &["ttl_turns", "externalize"], &format!("kinds.{kind}"))?;
            }
        }
    }
    Ok(())
}

/// Validiert die fertige Policy: Watermark-Ordnung, `max_share`-Bereich und ein
/// auflösbarer Tokenizer-Name — Fehler hier verhindern das Anlegen der Session.
fn validate_policy(policy: &PolicyConfig) -> Result<(), String> {
    let w = &policy.watermarks;
    if !(w.soft > 0.0 && w.soft < w.hard && w.hard < w.emergency && w.emergency <= 1.0) {
        return Err(format!(
            "--ctx-policy: ungültige Watermarks (erwartet 0 < soft < hard < emergency ≤ 1): \
             soft={}, hard={}, emergency={}",
            w.soft, w.hard, w.emergency
        ));
    }
    let share = policy.compaction.max_share;
    if !(share > 0.0 && share <= 1.0) {
        return Err(format!(
            "--ctx-policy: compaction.max_share muss in (0, 1] liegen, ist {share}"
        ));
    }
    if token_counter_for(&policy.tokenizer).is_none() {
        let available = if cfg!(feature = "tiktoken") {
            "heuristic, o200k, cl100k"
        } else {
            "heuristic (o200k/cl100k brauchen das Cargo-Feature `tiktoken`)"
        };
        return Err(format!(
            "--ctx-policy: unbekannter tokenizer '{}' — verfügbar: {available}",
            policy.tokenizer
        ));
    }
    Ok(())
}

/// Wählt den Token-Counter zum Policy-Namen; `None` = nicht auflösbar (unbekannt
/// oder Feature `tiktoken` fehlt).
fn token_counter_for(name: &str) -> Option<Box<dyn TokenCounter>> {
    match name {
        "heuristic" => Some(Box::new(HeuristicTokenCounter)),
        #[cfg(feature = "tiktoken")]
        "o200k" => Some(Box::new(TiktokenCounter::o200k())),
        #[cfg(feature = "tiktoken")]
        "cl100k" => Some(Box::new(TiktokenCounter::cl100k())),
        _ => None,
    }
}

/// Liest den in einem Snapshot eingefrorenen Tokenizer-Namen vorab (die Dienste
/// müssen VOR dem Laden der Session gebaut werden — Henne-Ei). Fehler ⇒
/// "heuristic"; der eigentliche Load meldet Probleme dann sauber.
fn frozen_tokenizer(snapshot_path: &PathBuf) -> String {
    std::fs::read_to_string(snapshot_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            v["session"]["policy"]["tokenizer"]
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| "heuristic".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    impl UsageEntry for Usage {
        fn same_model(&self, _: &Self) -> bool {
            true
        }

        fn add(&mut self, other: &Self) {
            Usage::add(self, other);
        }
    }

    /// Merging never books the tokens of one model on another.
    #[test]
    fn a_full_usage_buffer_keeps_the_total_of_each_model() {
        let buffer = Mutex::new(Vec::new());
        let one = Usage {
            input_tokens: 1,
            ..Usage::default()
        };
        record_usage(&buffer, (Some("a".to_string()), one));
        for _ in 0..MAX_ABGEHOLT + 5 {
            record_usage(&buffer, (Some("b".to_string()), one));
        }
        let buffer = buffer.into_inner().unwrap();
        assert_eq!(buffer.len(), MAX_ABGEHOLT);
        let of = |name: &str| -> u64 {
            let own = buffer.iter().filter(|(m, _)| m.as_deref() == Some(name));
            own.map(|(_, u)| u.input_tokens).sum()
        };
        assert_eq!((of("a"), of("b")), (1, MAX_ABGEHOLT as u64 + 5));
    }

    /// Past the bound the oldest entries merge: fewer entries, same total.
    #[test]
    fn usage_buffer_is_bounded_and_keeps_the_total() {
        let buffer = Mutex::new(Vec::new());
        let one = Usage {
            input_tokens: 3,
            output_tokens: 2,
            cached_input_tokens: 1,
        };
        for _ in 0..MAX_ABGEHOLT + 10 {
            record_usage(&buffer, one);
        }
        let buffer = buffer.into_inner().unwrap();
        assert_eq!(buffer.len(), MAX_ABGEHOLT);
        let mut total = Usage::default();
        buffer.iter().for_each(|u| total.add(u));
        let n = (MAX_ABGEHOLT + 10) as u64;
        assert_eq!(total.input_tokens, 3 * n);
        assert_eq!(total.output_tokens, 2 * n);
        assert_eq!(total.cached_input_tokens, n);
        assert_eq!(buffer[1], one, "only the oldest entries merge");
    }

    /// The call count does not depend on that bound: a merge loses the split
    /// of the usage, never a call.
    #[test]
    fn every_call_counts_beyond_the_usage_buffer() {
        let reported = Usage {
            input_tokens: 1,
            ..Usage::default()
        };
        let model = LlmCompactionModel {
            llm: Arc::new(crate::testing::FakeLlm::new(vec![]).with_complete_usage(reported)),
            usage: Arc::default(),
            call_count: Arc::default(),
        };
        let request = CompactionRequest {
            window: Vec::new(),
            prompt_template_id: String::new(),
            model: String::new(),
        };
        for _ in 0..MAX_ABGEHOLT + 1 {
            model.summarize(&request).unwrap();
        }
        assert_eq!(model.usage.lock().unwrap().len(), MAX_ABGEHOLT);
        assert_eq!(model.call_count.load(Ordering::SeqCst), MAX_ABGEHOLT + 1);
    }

    /// Lost facts must not count as saved: the segments they come from stay.
    #[test]
    fn facts_that_cannot_be_written_stop_the_compaction() {
        let dir = temp_dir("facts_unwritable");
        // A directory in the place of the file: every write fails.
        std::fs::create_dir_all(dir.join("facts.jsonl")).unwrap();
        let mut cfg = ManagedContextConfig::new(&dir);
        cfg.budget_tokens = 1_000;
        let ctx = ManagedContext::new(cfg, Arc::new(FakeLlm::new(vec![]))).unwrap();
        for i in 0..8 {
            ctx.add_user(&format!("{i}{}", "u ".repeat(100)));
            ctx.add_assistant(Some("a"), &[]);
        }
        let before = ctx.session.lock().unwrap().segments().len();
        assert!(!ctx.compact_now());
        assert_eq!(ctx.session.lock().unwrap().segments().len(), before);
        let events = serde_json::to_string(&ctx.take_events()).unwrap();
        assert!(events.contains("segment_appended"), "{events}");
        for unwanted in ["fact_promoted", "compaction_completed"] {
            assert!(!events.contains(unwanted), "{events}");
        }

        let memory = crate::memory::LongTermMemory::new(dir.join("facts.jsonl").to_str().unwrap());
        assert!(memory.remember("x", vec![]).starts_with("ERROR: "));
        assert_eq!(memory.len(), 1, "for this session");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The disk was full in the middle of a line, even inside a character.
    #[test]
    fn a_cut_off_fact_does_not_damage_the_next_one() {
        let dir = temp_dir("facts_cut_off");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("facts.jsonl");
        let mut content = br#"{"text":"first","tags":[]}"#.to_vec();
        content.extend(b"\n{\"text\":\"caf\xc3");
        std::fs::write(&path, content).unwrap();
        crate::memory::append_fact(&path, "third", "fact").unwrap();
        crate::memory::append_fact(&path, "fourth", "fact").unwrap();
        let memory = crate::memory::LongTermMemory::new(path.to_str().unwrap());
        assert_eq!(memory.len(), 3);
        assert!(memory.recall("third", 1).contains("third"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Die Naht für Frontends: ein promoteter Fakt geht in die Fakten-Datei
    /// UND an den Zuhörer — ohne Zuhörer nur in die Datei, wie bisher.
    #[test]
    fn promotete_fakten_erreichen_datei_und_zuhoerer() {
        let dir = std::env::temp_dir().join(format!("agentkit_facts_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("facts.jsonl");
        let listener: Arc<Mutex<Option<crate::FactListener>>> = Arc::default();
        let sink = FilePromotionSink {
            path: path.clone(),
            listener: listener.clone(),
        };
        let fact = |text: &str| PromotedFact {
            fact: text.to_string(),
            source_session: "s".to_string(),
            source_turn: 1,
            kind: "decision".to_string(),
        };

        sink.write(&fact("ohne Zuhörer"), "").unwrap();
        let gehoert: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let merker = gehoert.clone();
        *listener.lock().unwrap() = Some(Arc::new(move |text: &str, kind: &str| {
            merker
                .lock()
                .unwrap()
                .push((text.to_string(), kind.to_string()));
        }));
        sink.write(&fact("mit Zuhörer"), "").unwrap();

        let datei = std::fs::read_to_string(&path).unwrap();
        assert!(
            datei.contains("ohne Zuhörer") && datei.contains("mit Zuhörer"),
            "{datei}"
        );
        assert_eq!(
            *gehoert.lock().unwrap(),
            vec![("mit Zuhörer".to_string(), "decision".to_string())]
        );
        std::fs::remove_dir_all(&dir).ok();
    }
    use crate::testing::FakeLlm;

    #[test]
    fn append_failure_blocks_render_and_save_until_reset() {
        let ctx = ManagedContext::ephemeral(50_000, Arc::new(FakeLlm::new(vec![]))).unwrap();
        let other = ctx.clone();
        let invalid = AppendRequest::inline("system_prompt", Some(Role::System), "forbidden");
        append_fitted(&ctx, vec![invalid]);
        assert!(matches!(other.render(), Err(RenderError::Failed(_))));
        assert!(other.save().is_err());
        other.reset().unwrap();
        ctx.add_user("hello");
        assert!(ctx.messages().is_ok());
    }

    #[test]
    fn expansion_tool_returns_a_cursor_before_the_agent_truncates_the_page() {
        let ctx = ManagedContext::ephemeral(50_000, Arc::new(FakeLlm::new(vec![]))).unwrap();
        let mut tools = ToolRegistry::new();
        ctx.register_tool(&mut tools);
        let prefix = "x".repeat(crate::memory::TRUNCATE_LIMIT - 129);
        let request = AppendRequest {
            content: AppendContent::Blob {
                content: format!("{prefix}💡end").into_bytes(),
                content_type: "text/plain".into(),
                summary: Some("summary".into()),
            },
            ..AppendRequest::inline("tool_result", Some(Role::User), "")
        };
        let id = ctx.session.lock().unwrap().append_segment(request).unwrap();
        let mut args = json!({"segment_id": id.to_string()});
        let first = tools.call("expand_context_ref", args.clone()).unwrap();
        assert!(first.starts_with(&prefix));
        assert!(first.contains(&format!("offset={}", prefix.len())));
        assert!(first.len() <= crate::memory::TRUNCATE_LIMIT);
        args["offset"] = json!(prefix.len());
        assert_eq!(tools.call("expand_context_ref", args).unwrap(), "💡end");
    }

    /// The options of a context with a state directory work without one, too.
    #[test]
    fn an_ephemeral_context_uses_the_policy_and_the_compaction_model() {
        let (llm, small) = (
            Arc::new(FakeLlm::new(vec![])),
            Arc::new(FakeLlm::new(vec![])),
        );
        let config = |overlay: Value| ManagedContextConfig {
            budget_tokens: 1_000,
            policy_overlay: Some(overlay),
            compaction_llm: Some(small.clone()),
            ..ManagedContextConfig::new(PathBuf::new())
        };
        let overlay = json!({"tokenizer": "heuristic", "watermarks": {"soft": 0.3}});
        let ctx = ManagedContext::ephemeral_with(config(overlay), llm.clone()).unwrap();
        assert_eq!(
            ctx.session
                .lock()
                .unwrap()
                .session()
                .policy()
                .watermarks
                .soft,
            0.3
        );
        for i in 0..6 {
            ctx.add_user(&format!("message {i}: {}", "z".repeat(800)));
        }
        let _ = ctx.messages();
        assert!(small.complete_calls() > 0);
        assert_eq!(llm.complete_calls(), 0);
        let unknown = config(json!({"watermark": 1}));
        assert!(ManagedContext::ephemeral_with(unknown, llm).is_err());
    }

    /// The agent appends the result. External text must not come back a second
    /// time, as a message of the user.
    #[test]
    fn an_expanded_reference_is_in_the_context_once() {
        let ctx = ManagedContext::ephemeral(50_000, Arc::new(FakeLlm::new(vec![]))).unwrap();
        let mut tools = ToolRegistry::new();
        ctx.register_tool(&mut tools);
        ctx.add_user("Read the page.");
        let request = AppendRequest {
            content: AppendContent::Blob {
                content: b"PAGE text".to_vec(),
                content_type: "text/plain".into(),
                summary: Some("summary".into()),
            },
            ..AppendRequest::inline("ref", Some(Role::User), "")
        };
        let id = ctx.session.lock().unwrap().append_segment(request).unwrap();
        let args = json!({"segment_id": id.to_string()});
        let call = json!({"id": "c1", "function":
            {"name": "expand_context_ref", "arguments": args.to_string()}});
        ctx.add_assistant(None, &[call]);
        let page = tools.call("expand_context_ref", args).unwrap();
        ctx.add_tool_result("c1", "expand_context_ref", &page);
        assert_eq!(ctx.expand(&id.to_string()), "PAGE text");

        let messages = ctx.messages().unwrap();
        let holds = |m: &&Value| m["content"].as_str().is_some_and(|t| t.contains("PAGE"));
        let roles: Vec<&Value> = messages.iter().filter(holds).map(|m| &m["role"]).collect();
        assert_eq!(roles, ["tool"], "{messages:?}");
    }

    /// The notice has to survive as well when the host appends the text.
    #[test]
    fn a_large_reference_and_its_notice_fit_one_segment() {
        let ctx = ManagedContext::ephemeral(50_000, Arc::new(FakeLlm::new(vec![]))).unwrap();
        let request = AppendRequest {
            content: AppendContent::Blob {
                content: vec![b'x'; 2 * MAX_INLINE_BYTES],
                content_type: "text/plain".into(),
                summary: None,
            },
            ..AppendRequest::inline("ref", Some(Role::User), "")
        };
        let id = ctx.session.lock().unwrap().append_segment(request).unwrap();
        let text = ctx.expand(&id.to_string());
        assert!(text.len() <= MAX_INLINE_BYTES, "{}", text.len());
        assert!(text.ends_with(&format!("offset={})]", MAX_INLINE_BYTES - 128)));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit_ctx_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Ein Inhalt über ctxmans 1-MiB-Limit darf nicht lautlos verschwinden: er
    /// landet gekürzt und mit Hinweis im Kontext, das Tool-Paar bleibt vollständig.
    #[test]
    fn zu_grosser_inhalt_wird_sichtbar_gekuerzt_statt_verschluckt() {
        let llm = Arc::new(FakeLlm::new(vec![]));
        let ctx = ManagedContext::ephemeral(50_000, llm).unwrap();
        let big = "ä".repeat(700_000); // 1,4 MiB, Mehrbyte-Zeichen an der Schnittkante

        ctx.add_user(&big);
        ctx.add_assistant(
            None,
            &[json!({"id": "c1", "function": {"name": "read_file", "arguments": "{}"}})],
        );
        ctx.add_tool_result("c1", "read_file", &big);

        let s = ctx.session.lock().unwrap();
        let kinds: Vec<&str> = s.segments().iter().map(|seg| seg.kind()).collect();
        assert_eq!(kinds, vec!["user_msg", "tool_call", "tool_result"]);
        for seg in [&s.segments()[0], &s.segments()[2]] {
            let content = seg.content().unwrap();
            assert!(content.len() <= 1_048_576);
            assert!(content.contains("[gekürzt: "), "Kürzungshinweis fehlt");
        }
    }

    /// Zwischen 95 % und 100 % des Budgets empfiehlt ctxman keinen GC. Ohne die
    /// Sonderbehandlung blieb der Kontext dort liegen, bis der Render scheiterte.
    #[test]
    fn emergency_stufe_loest_den_gc_aus() {
        let dir = temp_dir("emergency");
        let llm = Arc::new(FakeLlm::new(vec![]));
        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.budget_tokens = 1_000;
        cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
        let ctx = ManagedContext::new(cfg, llm.clone()).unwrap();
        // 8 × 120 Tokens = 960: über emergency (950), unter dem vollen Budget.
        for i in 0..8 {
            if i % 2 == 0 {
                ctx.add_user(&"u".repeat(480));
            } else {
                ctx.add_assistant(Some(&"a".repeat(480)), &[]);
            }
        }

        let messages = ctx.messages().unwrap();

        assert!(llm.complete_calls() > 0, "kein GC auf der Emergency-Stufe");
        let text = serde_json::to_string(&messages).unwrap();
        assert!(text.contains("komprimierte Zusammenfassung"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #649: a compaction that fails says so, in the events and for `/compact`.
    #[test]
    fn a_failing_compaction_leaves_an_event_and_its_reason() {
        struct Refused;
        impl Llm for Refused {
            fn complete(
                &self,
                _: &[Value],
                _: Option<&[Value]>,
            ) -> Result<crate::llm::Message, String> {
                Err("HTTP 401".into())
            }
            fn stream(
                &self,
                _: &[Value],
                _: Option<&[Value]>,
            ) -> Result<crate::llm::ChunkStream, String> {
                Err("not used".into())
            }
        }
        let dir = temp_dir("compaction_failed");
        let mut cfg = ManagedContextConfig::new(&dir);
        cfg.budget_tokens = 10_000;
        let ctx = ManagedContext::new(cfg, Arc::new(Refused)).unwrap();
        let failed = |ctx: &ManagedContext| {
            let mut events = ctx.take_events();
            events.retain(|e| e["event_type"] == "compaction_failed");
            events
        };
        for i in 0..14 {
            ctx.add_user(&format!("{i} {}", "word ".repeat(400)));
            ctx.add_assistant(Some(&"text ".repeat(400)), &[]);
            if ctx.render().is_err() {
                break;
            }
        }
        let events = failed(&ctx);
        assert!(!events.is_empty(), "nothing told about the failure");
        assert_eq!(events[0]["payload"]["level"], "major");
        let error = events[0]["payload"]["error"].as_str().unwrap();
        assert!(error.contains("HTTP 401"), "{error}");

        ctx.compact_now();
        assert_eq!(failed(&ctx).len(), 1);
        assert!(ctx.compaction_error().unwrap().contains("HTTP 401"));
        ctx.reset().unwrap();
        assert!(!ctx.compact_now());
        assert_eq!(ctx.compaction_error(), None, "nothing to do is no failure");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #650: `/context` shows the size ctxman works with, the hints that stand
    /// for externalized segments included.
    #[test]
    fn segment_stats_count_the_hints_of_externalized_segments() {
        let dir = temp_dir("stats_hints");
        let mut cfg = ManagedContextConfig::new(&dir);
        cfg.budget_tokens = 10_000;
        let ctx = ManagedContext::new(cfg, Arc::new(FakeLlm::new(vec![]))).unwrap();
        for i in 0..20 {
            let id = format!("c{i}");
            let call = serde_json::json!({"id": id, "type": "function",
                "function": {"name": "read_file", "arguments": "{}"}});
            ctx.add_assistant(None, &[call]);
            let text = format!("{i} {}", "word ".repeat(2_500));
            ctx.add_tool_result(&id, "read_file", &text);
            ctx.render().unwrap();
        }
        let (stats, _) = ctx.segment_stats();
        assert!(stats.iter().map(|s| s.externalized).sum::<usize>() > 5);
        let shown: u64 = stats.iter().map(|s| s.tokens).sum();
        assert_eq!(shown as i64, ctx.tokens_total());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #651: a policy field without an effect is refused, not accepted silently.
    #[test]
    fn policy_fields_of_a_kind_without_an_effect_are_refused() {
        let check = |kind: Value| {
            let overlay = serde_json::json!({"kinds": {"tool_result": kind}});
            check_overlay_keys(overlay.as_object().unwrap())
        };
        assert_eq!(
            check(serde_json::json!({"ttl_turns": 3, "externalize": true})),
            Ok(())
        );
        let error = check(serde_json::json!([3, true, true, true])).unwrap_err();
        assert!(
            error.contains("kinds.tool_result must be a JSON object"),
            "{error}"
        );
        for key in ["refetchable", "promote"] {
            for value in [true, false] {
                let error = check(serde_json::json!({ key: value })).unwrap_err();
                let field = format!("kinds.tool_result.{key} has no effect");
                assert!(error.contains(&field), "{error}");
            }
        }
    }
}
