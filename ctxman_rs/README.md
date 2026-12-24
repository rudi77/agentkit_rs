# ctxman (Rust)

Rust-Port des **ctxman**-Cores — Context-Management für LLM-Agents als eigenständige,
synchrone Bibliothek. Portiert aus dem C#/.NET-9-Service (`ctxman`-Repo,
Spec `docs/ctxman-spec.md` v0.2); das Web-Interface (ASP.NET, EF Core/Postgres,
Auth/Tenancy) wurde bewusst nicht übernommen.

Mentales Modell: Speicherverwaltung. Die **Static-Region** (System-Prompt, Tool-Defs) ist
epoch-versioniert und innerhalb einer Epoche immutable; das **Working Set** (Messages,
Tool-Ergebnisse, Skills) wird von einem **Garbage Collector** bewirtschaftet —
Clean-Page-Eviction, Externalisierung in einen content-addressed Blob Store, TTL-Eviction
auf Unit-Ebene (Minor GC) sowie LLM-gestützte Compaction mit vorgelagerter Fact-Promotion
(Major GC). Die Render-Pipeline erzeugt deterministische, byte-stabile Provider-Requests
(Anthropic/OpenAI) — identischer Segment-Stand ⇒ identische Bytes ⇒ stabile Prompt-Caches.

ctxman ruft **nie** selbst das LLM des Agents auf (Non-Goal N1): Compaction/Promotion laufen
über die vom Host implementierten Traits `CompactionModel` und `PromotionSink`.

## Schnellstart

```rust
use ctxman::domain::{PolicyConfig, RenderScope, Role};
use ctxman::{AppendRequest, ContextSession, CtxmanServices, RenderOptions, StaticSegmentSpec};

let mut session = ContextSession::new(PolicyConfig::default_policy(), CtxmanServices::default());

// Static-Region nur über den Epoch-Bump (Spec §4.2, I1):
session.bump_static_epoch(vec![StaticSegmentSpec {
    kind: "system_prompt".into(),
    role: Some(Role::System),
    content: "Du bist ein hilfreicher Agent.".into(),
    source: Some("core".into()),
}])?;

session.append_segment(AppendRequest::inline("user_msg", Some(Role::User), "Hallo"))?;

let out = session.render(RenderOptions {
    provider: "anthropic".into(),   // oder "openai"
    scope: RenderScope::Path,
    turn_advance: true,
})?;
// out.request_fragment  → { system, tools[], messages[] } für den Provider-Call
// out.recommended_gc    → Some(Minor|Major), wenn Watermarks überschritten sind
// out.cache_prefix_hash → Determinismus-Messpunkt (Spec §6)

session.run_minor_gc()?;            // Externalisierung + TTL-Eviction (Spec §3.2)
# Ok::<(), ctxman::CtxmanError>(())
```

## Dokumentation und Beispiele

- **Entwicklerhandbuch:** [`docs/USER_MANUAL.md`](docs/USER_MANUAL.md) — mentales Modell,
  alle Operationen, Policies, GC, Traits, Fehlerbehandlung, Agent-Loop-Integration.
- **API-Referenz:** `cargo doc --open` (deutsche rustdoc-Kommentare auf der gesamten
  Public API, mit `// Spec §x.y`-Verweisen an den Invarianten).
- **Beispiele** (`cargo run --example <name>`):

| Beispiel | Zeigt |
|---|---|
| `basic` | Session, Static-Setup, Append, Render, Minor GC, Page Fault, Events |
| `frames` | Subagent-Stack: push/pop, isolierte Frame-Sicht, LIFO-Disziplin, Return-Segment |
| `major_gc` | eigenes `CompactionModel` + `PromotionSink`, Watermark → Major GC, Promotion vor Compaction |
| `persistence` | FileSystem-Blob-Store + Snapshot: „Neustart" mit identischem Cache-Prefix-Hash |

- **Tests als Verhaltens-Spezifikation:** `tests/orchestration.rs` liest sich als
  Regelkatalog des API-Verhaltens; `tests/golden/` sind die byte-genauen
  Konformanz-Fixtures aus dem C#-Original.

## Features

| Feature | Inhalt |
|---|---|
| *(default)* | Kompletter Kern, offline, ohne HTTP/TLS |
| `http` | `AnthropicCompactionModel` + `WebhookPromotionSink` über ureq |
| `tiktoken` | `TiktokenCounter` (o200k/cl100k). The default remains the chars/4 estimate. |

## Konformität zum C#-Original

Die deterministische Kern-Logik (Domain-Invarianten I1–I5, `RenderPlanner`,
`MinorCollector`, `MajorCollector`, `UnitGrouping`, kanonisches JSON, Provider-Adapter,
Watermarks) ist ein verhaltenstreuer Port. Die Golden-Fixtures
`tests/golden/render-{anthropic,openai}.json` sind byte-identische Kopien aus dem C#-Repo
und werden byte-genau reproduziert (Konformanz-Orakel, Spec §4.6/I4).

## Bewusste Unterschiede zum C#-Original

- **Token counting**. The optional tiktoken counter limits each call to 768 bytes
  to avoid slow byte-pair merges and regex stack overflow. Both encodings start a
  new piece at an ASCII space after a non-whitespace character. When no such break
  fits, the counter cuts at a UTF-8 character boundary. This can change the count
  within that gap. The test cases differ by at most four tokens per cut on average.
- **Kein Service, kein HTTP-API**: Die Endpunkt-Logik (Render-Hot-Path, Append, Frames,
  Epoch-Bump, GC-Ausführung) lebt als Methoden auf `ContextSession`; HTTP-Statuscodes
  (409/413/422/…) werden zu typisierten `CtxmanError`-Varianten.
- **Single-Tenant, in-process**: `tenant_id`, Auth-Modi, Idempotency-Keys, Prometheus-
  Metriken, Worker/Queues, Advisory-Locks, Azure-Blob/Cold-Storage und Blob-Sweep entfallen.
  `&mut`-Exklusivität ersetzt die optimistic concurrency der DB; die `context_version`
  bleibt als beobachtbare Monotonie-Garantie erhalten (Spec §4.4).
- **GC on demand**: Statt Hintergrund-Workern liefert `render` eine
  `recommended_gc`-Empfehlung (soft ⇒ Minor, hard ⇒ Major); der Host ruft
  `run_minor_gc()`/`run_major_gc()` explizit. Die synchrone Emergency-Eviction im
  Render-Hot-Path (Spec §3.1) ist unverändert.
- **Synchron statt async**: alle C#-`async`-Interfaces (`IBlobStore`, `ICompactionModel`,
  `IPromotionSink`) sind synchrone Traits; kein tokio (Konvention von `agent_framework_rs`).
- **Persistenz**: EF Core/Postgres → JSON-Snapshots (`snapshot()`/`save_to_file`/
  `load_from_file`); Blob-Inhalte liegen weiterhin content-addressed im `BlobStore`.
  `save_to_file` schreibt über eine Temp-Datei im selben Verzeichnis plus Rename — ein
  Absturz mitten im Schreiben lässt den vorherigen Snapshot stehen.
- **Notfall-Render**: Nach der synchronen Emergency-Eviction wird neu geplant und
  gerendert; das Fragment enthält die eben entfernten Segmente nicht mehr und passt zum
  gemeldeten `tokens_total`. Die gemeldete Watermark bleibt die Stufe vor der Eviction.
  Verwaist die Eviction dabei einen `tool_call`, liefert der Render `IncompleteUnits`.
- **Expanded references stay**: The Minor GC does not externalize a `ref_expansion` segment
  or a `tool_result` whose `source` is `expand_context_ref`, also with `externalize: true`
  for their kind. Above Soft they would otherwise be replaced by a new reference before the
  model saw them once.
- **Major GC**: Der Modell-Call der Zusammenfassung läuft vor Fact-Extraction und
  Sink-Write (Mutationen und Event-Reihenfolge unverändert: `fact_promoted` zuerst) —
  scheitert die Zusammenfassung, wird kein Fakt geschrieben und ein Retry promotet nicht
  doppelt. Eine leere oder nur aus Whitespace bestehende Zusammenfassung ist ein
  `Compaction`-Fehler; der Zustand bleibt unverändert.
- **No promotion sink**: `PromotionSink` is optional. Without one, facts are neither
  extracted nor stored, and Major GC, frame pop and archiving go on as usual.
- **Events**: Outbox-Tabelle → interner Puffer plus optionalem synchronem `EventSink`.
  `drain_events()` entnimmt, `events()`/`events_after(seq)` lesen ohne zu entnehmen
  (Cursor wie `GET /events?after_seq`). Für die Auditierbarkeits-Zusage der Spec (G6)
  reicht der Puffer nicht — wer den Verlauf behalten will, hängt eine dauerhafte Senke
  ein; `JsonlEventSink` schreibt den Strom append-only in eine Datei. Zusätzlich zum
  C#-Vokabular emittiert der Port `session_archived` (dort ein reines
  Live-Discovery-Signal, das nie in der Outbox landet — hier gibt es keinen zweiten
  Kanal). `blob_swept` entfällt mit dem nicht portierten Mark-and-Sweep (§7.1).
- **Kanonisches JSON**: `System.Text.Json` escapet non-ASCII/HTML-Zeichen als `\uXXXX`,
  serde_json emittiert rohes UTF-8. Die Golden-Fixtures sind rein ASCII und bleiben
  byte-identisch; für beliebige Inhalte gilt Intra-Bibliotheks-Determinismus (I4), nicht
  Byte-Parität mit C#. JSON-Keys der Render-Ausgabe müssen ASCII sein (Sortier-Parität).
  Floats (z. B. `"default": 0.5` in einem Tool-Schema) werden in Debug wie Release
  deterministisch serialisiert; Zahlenformat-Parität mit C# gilt nur für Integer.
- **OpenAI-Adapter, Textblöcke**: Mehrere Textblöcke einer coalescten Nachricht werden
  mit einer Leerzeile (`"\n\n"`) verbunden statt direkt aneinandergehängt — sonst klebt
  etwa die Compaction-Zusammenfassung an der folgenden User-Nachricht. Die
  Golden-Fixtures enthalten keinen solchen Fall und bleiben byte-identisch.
- **Page Fault**: `expand_ref()` übernimmt zusätzlich die Client-SDK-Rolle aus Spec §3.4
  und hängt das Ergebnis direkt als `ref_expansion`-Segment an. Ein Blob über dem
  Inline-Limit (1 MiB) wird gekürzt expandiert, mit einem Hinweis, wie viele Bytes fehlen;
  die Kürzung steht fest, bevor `last_referenced_turn` und `ref_expanded` geschrieben werden.
- **Reading a page without a segment**: `read_ref_page()` is the page fault for a host
  that appends the tool result itself. It marks the source as used and records
  `ref_expanded`, but adds no `ref_expansion` segment.
- **Append-Erweiterung**: `AppendRequest` kennt `refetchable`/`origin` (Spec §2.2), die der
  C#-Endpunkt nicht entgegennimmt; der Blob-Pfad nimmt rohe Bytes an und schreibt selbst in
  den `BlobStore` (statt separatem Upload-Endpunkt).
- **Archived sessions are read-only**: after `archive()`, mutating calls (append, frame
  push and pop, epoch bump, GC, pin, ref expansion, render) fail with
  `CtxmanError::SessionArchived`.
- **Snapshot schema version**: `SessionSnapshot` carries `schema_version`; older files
  without it load as version 0, newer versions than the build knows are rejected.
- **Frame-Guard**: ein bereits gepoppter Frame kann nicht erneut gepoppt werden
  (`FrameDiscipline`-Fehler) — im Service verhindern das Idempotency-Keys. Ohne
  konfiguriertes `CompactionModel` wird die Promotion beim Frame-Pop übersprungen.
- **Archivierung**: `archive()` führt wie das C#-Original die **terminale Promotion**
  (Spec §4.3) über alle verbliebenen Working-Segmente aus, bevor der Status wechselt —
  gepinnte eingeschlossen, denn `task`/`decision` landen nie in einem Compaction-Fenster.
  Schlägt sie fehl, wird nicht archiviert und der Fehler propagiert (C#: retrybarer
  `503 promotion_failed`); ein Retry ist sicher, weil noch nichts mutiert wurde. Statt
  der Idempotency-Keys des Service schützt ein Status-Guard vor dem zweiten Lauf.
- **Summary-Kürzung** (200 Zeichen + „…") zählt Unicode-Zeichen statt UTF-16-Code-Units;
  die Token-Heuristik zählt wie C# UTF-16-Code-Units (`encode_utf16`).
- **Externalized segments** are charged for the text that is rendered in their place: the
  summary plus the reference hint, also without a summary. The C# original charges the
  summary only. Restoring a snapshot counts them again, so older sessions are covered.
- **`tokens_total` covers the rendered scope**: a render with `RenderScope::Frame` is charged
  for the static region and the segments it contains. The C# original charges all live and
  externalized segments of the session.
- **Zeit** als Unix-Millis (`i64`) mit injizierbarer Clock statt `DateTimeOffset`.

## Fixes shared with the C# implementation

[Upstream commit 41a0324](https://github.com/rudi77/ctxman/commit/41a03242672404a09f2e2b4bafbf36dc15fb8200)
adopted five fixes identified during the Rust port:

- Externalizing a segment charges the summary's token count, releasing budget.
- Compaction keeps live and externalized members of each unit together. A pin
  protects the entire unit, including the tool call and its result.
- The summary has the user role so the next model request includes it.
- Popping a frame charges the tokens of the returned segment.
- Both provider adapters pair a tool result with its call, even when the host
  supplies a missing result later. Sorting by sequence number alone can put
  unrelated messages between them.

The Anthropic adapter uses the same summary and fact extraction prompts as
`CompactionPrompts.cs`. Each summary carries forward earlier findings, and a
window without durable facts may produce an empty fact list. The adapter
rejects responses truncated at `max_tokens`. Both prompts receive the tool
name when available, for example `[tool_call: run_shell]`.

## Long sessions: render cost and snapshot growth

Evicted and compacted segments keep their content (I3), so the snapshot carries the
whole history. `tests/long_session.rs` drives a synthetic 500-turn coding session
(one `read_file` round trip per turn, a user message every tenth and an assistant
note every third turn, `tool_result` TTL 12, budget 16,000 tokens) and measures per
100-turn window. The host loop is a plain one: it runs the GC ctxman recommends at once
(Minor on Soft, Major then Minor on Hard) and records the request rendered before that
GC. agentkit batches TTL-only evictions at Soft and renders again after a GC, so it
sends at most the sizes below. Release build, one run of three; sizes were identical
in all runs, times depend on the machine and drifted by up to 1.5x between runs on a
loaded machine:

| Turn | Render median / p95 | Minor GC median | Major + Minor GC median | Request max | Segments (live / ext. / evicted / compacted) | Snapshot | Save (serialize) | Dead content | Snapshot without it |
|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|
| 100 | 0.34 / 0.61 ms | 40 µs | 71 µs | 60 KB | 248 (33 / 2 / 129 / 84) | 450 KB | 0.8 ms | 268 KB | 177 KB |
| 200 | 0.34 / 0.52 ms | 61 µs | 91 µs | 61 KB | 495 (34 / 2 / 291 / 168) | 901 KB | 1.6 ms | 573 KB | 317 KB |
| 300 | 0.33 / 0.45 ms | 90 µs | 119 µs | 61 KB | 743 (34 / 2 / 455 / 252) | 1,352 KB | 2.5 ms | 879 KB | 458 KB |
| 400 | 0.33 / 0.37 ms | 114 µs | 134 µs | 61 KB | 990 (33 / 2 / 618 / 337) | 1,803 KB | 3.0 ms | 1,184 KB | 597 KB |
| 500 | 0.32 / 0.38 ms | 144 µs | 185 µs | 61 KB | 1,237 (34 / 2 / 780 / 421) | 2,254 KB | 5.3 ms | 1,489 KB | 737 KB |

Each window has about 60 to 80 Minor-only GC runs and 4 Major-plus-Minor runs, so the
last median rests on few samples.

"Dead content" is the `content` of evicted and compacted segments. No ctxman path
reads it again: render, ref expansion, compaction windows and the terminal promotion
read only live and externalized segments. Hosts may still read it: agentkit's
`ManagedContext::segment_details` (trace, TUI, agentkit-viz) shows a 200-character
preview of every segment, taken from `content` before `summary`. Loading the turn-500
snapshot (parse and restore) takes about 4 ms.

Findings:

- **Render time did not grow measurably with the history.** It stayed at about
  0.3 to 0.5 ms while the segment count grew fivefold; run-to-run noise is of the same
  order, so a small per-segment cost cannot be ruled out. The planner passes over all
  segments; the test times the whole render, not planning and serialization apart.
- **The request stayed at about 60 KB** in this scenario because the budget bounds it.
  At the time of this measurement the reference hint of an externalized segment was not
  charged. It is now, so many externalized segments cross the watermarks like other text.
  The budget covers the text of the segments. JSON structure, role names, the
  `expand_context_ref` tool definition and the separators between joined blocks come on
  top, so keep a reserve below the model's context window.
- **The snapshot grows linearly**, about 4.5 KB per turn: 2.25 MB after 500 turns.
  Two thirds of it is dead content; the rest is the metadata of retained segments
  (about 600 bytes each in pretty JSON). Linear extrapolation: about 22 MB after
  5,000 turns. agentkit saves once per run, not per model call.
- **The Minor GC grows linearly** (40 µs to 144 µs) because it plans over all
  segments, including evicted ones. Still negligible next to a model call.

Recommendation: **keep retention as it is for now.** No measured cost justifies a
semantic change at these sizes. If very long sessions make the snapshot a problem,
dropping the content of evicted and compacted segments is the largest lever (−67 %
here) and needs no snapshot migration: `content` is already optional, I2 constrains
only live and externalized segments, and the test `dead_content_is_not_rendered`
shows that a snapshot without that content loads and renders byte-identically. The
cost is the audit trail of evicted content (I3), and host views that read it change:
agentkit's segment previews would fall back to the summary for compacted segments and
go empty for evicted ones without a summary. A cap on retained segments would also
bound the metadata, but it changes what a snapshot can answer about the past and needs
its own rule; decide that only if metadata growth becomes the problem.

## Tests

```
cargo test                  # Kern (offline), inkl. Golden-Byte-Vergleich
cargo test --all-features   # zusätzlich http-/tiktoken-Kompilate
cargo clippy --all-targets --all-features
```

`tests/features.rs` prüft die **Nähte zwischen den Bausteinen** (Frame-Scope für Sub-Agents,
Pin gegen beide GC-Stufen, Units unter Eviction und Verdichtung, Watermark-Leiter,
Snapshot-Neustart mit Blob, Page-Fault-Lebensverlängerung, `on_tool_removed`,
Session-Isolation) — die anderen Suiten decken die Bausteine je für sich ab. Der Fehler, der
die Polyglot-Tasks kostete, saß in keiner Einzelsuite, sondern dazwischen.

`tests/long_session.rs` measures render cost and snapshot growth over 500 turns (see
"Long sessions" above); its assertions pin only sizes and byte equality, never times.
Print the numbers with `cargo test --release --test long_session -- --nocapture`.
