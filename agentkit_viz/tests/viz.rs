//! Tests ohne Netz nach außen: der Trace-Leser und die Projektionen laufen
//! gegen eine Fixture-Datei, der Server gegen sich selbst auf `127.0.0.1`.
//!
//! Der HTTP-Client der Server-Tests ist ein `TcpStream` und zwanzig Zeilen —
//! bewusst keine Client-Dependency für ein Werkzeug, das genau einen Server
//! anspricht, den es selbst gestartet hat.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

use agentkit_viz::{TraceReader, TraceState, VizConfig, VizServer};
use serde_json::{json, Value};

// ------------------------------------------------------------------ Helfer

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_viz_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn zeile(seq: u64, source: &str, etype: &str, data: Value) -> String {
    json!({
        "schema_version": "1",
        "seq": seq,
        "at_ms": 1_700_000_000_000u64 + seq,
        "task_id": -1,
        "source": source,
        "etype": etype,
        "data": data,
    })
    .to_string()
}

/// Ein kleiner Beispiel-Trace: Haupt-Agent mit einem Tool-Aufruf und
/// Kontext-Datensatz, dazu ein Sub-Agent und ein Schwarm-Mitglied.
fn beispiel_trace(pfad: &Path) {
    let zeilen = [
        zeile(1, "", "step", json!({"step": {"step": 1}})),
        zeile(
            2,
            "",
            "tool_call",
            json!({"tool_call": {"name": "read_file", "args": {"path": "a.txt"}}}),
        ),
        zeile(
            3,
            "",
            "tool_result",
            json!({"tool_result": {"name": "read_file", "result": "Inhalt"}}),
        ),
        zeile(
            4,
            "explorer:Wien",
            "tool_call",
            json!({"tool_call": {"name": "grep", "args": {}}}),
        ),
        zeile(
            5,
            "coder",
            "structured",
            json!({"structured": {"kind": "swarm_event", "payload": {"turn_completed": {"agent": "coder"}}}}),
        ),
        zeile(6, "", "final", json!({"final": "Ergebnis: 42"})),
        zeile(7, "", "done", json!("done")),
        zeile(
            8,
            "",
            "structured",
            json!({"structured": {"kind": "context_snapshot", "payload": {
                "messages_from": 0,
                "messages_total": 2,
                "messages": [
                    {"role": "system", "content": "System"},
                    {"role": "user", "content": "Frage"}
                ],
                "report": {"segments": [{"label": "System-Prompt", "tokens": 10, "count": 1, "note": null}],
                           "total": 10, "budget": 8000, "managed": false}
            }}}),
        ),
    ];
    std::fs::write(pfad, format!("{}\n", zeilen.join("\n"))).unwrap();
}

fn gelesen(dir: &Path) -> (TraceState, TraceReader) {
    let pfad = dir.join("trace-1-1.jsonl");
    beispiel_trace(&pfad);
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);
    (state, reader)
}

/// `token_usage`-Zeilen werden je Agent summiert — die Grundlage der
/// Verbrauchsangabe in der Agentenliste.
#[test]
fn token_usage_wird_je_agent_summiert() {
    let dir = tmp("tokens");
    let pfad = dir.join("trace-1-1.jsonl");
    let u = |i: u64, o: u64, c: u64| json!({"token_usage": {"input_tokens": i, "output_tokens": o, "cached_input_tokens": c}});
    let zeilen = [
        zeile(1, "", "token_usage", u(100, 10, 0)),
        zeile(2, "explorer:x", "token_usage", u(50, 5, 0)),
        zeile(3, "", "token_usage", u(130, 7, 100)),
    ];
    std::fs::write(&pfad, format!("{}\n", zeilen.join("\n"))).unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);
    let agents = serde_json::to_value(state.agents()).unwrap();
    let haupt = agents
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "")
        .unwrap();
    assert_eq!(
        haupt["tokens"],
        json!({"input_tokens": 230, "output_tokens": 17, "cached_input_tokens": 100})
    );
    let sub = agents
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "explorer:x")
        .unwrap();
    assert_eq!(sub["tokens"]["input_tokens"], 50);
    assert!(state.timeline()[0].label.starts_with("Tokens: 100 ein"));
}

/// Ein eingespieltes Hintergrund-Ergebnis ist ein eigener Eintrag in der
/// Zeitleiste und gehört — als User-Nachricht — in den rekonstruierten Kontext
/// des Orchestrators, denn genau so hat er es zu sehen bekommen.
#[test]
fn hintergrund_ergebnis_in_zeitleiste_und_kontext() {
    let dir = tmp("hintergrund");
    let pfad = dir.join("trace-1-1.jsonl");
    let zeilen = [zeile(
        1,
        "lead",
        "background_result",
        json!({"background_result": {"id": "bg-1", "kind": "explorer", "result": "drei Treffer"}}),
    )];
    std::fs::write(&pfad, format!("{}\n", zeilen.join("\n"))).unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    assert_eq!(
        state.timeline()[0].label,
        "Hintergrund bg-1 (explorer) → drei Treffer"
    );
    let kontext = state.context("lead");
    assert_eq!(kontext.messages.len(), 1);
    assert_eq!(kontext.messages[0]["role"], "user");
    let inhalt = kontext.messages[0]["content"].as_str().unwrap();
    assert!(inhalt.starts_with("[Hintergrund] Sub-Agent bg-1 (explorer) ist fertig"));
    assert!(inhalt.ends_with("drei Treffer"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Planning Mode schreibt `planning`-Zeilen; früher fielen sie auf
/// `Unbekannt` und zeigten nur „(unbekannter Ereignistyp)". Zusatzfelder einer
/// neueren Version und fehlende Listen dürfen das Lesen nicht brechen.
#[test]
fn planung_steht_lesbar_im_verlauf() {
    let dir = tmp("planung");
    let pfad = dir.join("trace-1-1.jsonl");
    let zeilen = [zeile(
        1,
        "",
        "planning",
        json!({"planning": {
            "approach": "klein anfangen",
            "steps": [{"id": "s1", "step": "lesen", "neu": true}, {"id": "s2", "step": "bauen", "depends_on": ["s1"]}],
            "zusatz": 1
        }}),
    )];
    std::fs::write(&pfad, format!("{}\n", zeilen.join("\n"))).unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    assert_eq!(
        state.timeline()[0].label,
        "Planung mit 2 Schritt(en): klein anfangen"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------ Lesen

/// Der Leser holt beim zweiten Aufruf NUR das, was seither dazugekommen ist —
/// das ist der ganze Trick am Live-Mitschauen (Offset statt Neulesen).
#[test]
fn tailen_liefert_nur_neue_zeilen() {
    let dir = tmp("tail");
    let pfad = dir.join("t.jsonl");
    std::fs::write(
        &pfad,
        format!("{}\n", zeile(1, "", "step", json!({"step": {"step": 1}}))),
    )
    .unwrap();

    let mut reader = TraceReader::open(&pfad);
    assert_eq!(reader.read_new().unwrap().events.len(), 1);
    assert!(
        reader.read_new().unwrap().events.is_empty(),
        "nichts Neues, nichts geliefert"
    );

    let mut datei = std::fs::OpenOptions::new()
        .append(true)
        .open(&pfad)
        .unwrap();
    writeln!(datei, "{}", zeile(2, "", "done", json!("done"))).unwrap();
    let neu = reader.read_new().unwrap();
    assert_eq!(neu.events.len(), 1);
    assert_eq!(neu.events[0].seq, 2);
    assert!(!neu.neu_begonnen, "die Datei ist nur gewachsen");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Schreiber kann mitten in einer Zeile stecken. Die halbe Zeile bleibt
/// liegen, bis sie vollständig ist — sie darf weder Fehler noch Datenverlust
/// erzeugen.
#[test]
fn abgeschnittene_letzte_zeile_wird_toleriert() {
    let dir = tmp("halb");
    let pfad = dir.join("t.jsonl");
    let ganz = zeile(1, "", "step", json!({"step": {"step": 1}}));
    let halb = zeile(2, "", "final", json!({"final": "unvollstän"}));
    std::fs::write(&pfad, format!("{ganz}\n{}", &halb[..halb.len() - 20])).unwrap();

    let mut reader = TraceReader::open(&pfad);
    let erst = reader.read_new().unwrap();
    assert_eq!(erst.events.len(), 1, "nur die vollständige Zeile");

    // Der Schreiber macht die Zeile fertig.
    std::fs::write(&pfad, format!("{ganz}\n{halb}\n")).unwrap();
    let dann = reader.read_new().unwrap();
    assert_eq!(dann.events.len(), 1);
    assert_eq!(
        dann.events[0].seq, 2,
        "die nachgereichte Zeile kommt vollständig an"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein neuerer agentkit darf Ereignistypen ergänzen, ohne den Betrachter
/// unbrauchbar zu machen — die Rohform bleibt erhalten.
#[test]
fn unbekannte_nutzlast_wird_nicht_verworfen() {
    let dir = tmp("unbekannt");
    let pfad = dir.join("t.jsonl");
    std::fs::write(
        &pfad,
        format!(
            "{}\n",
            zeile(1, "", "telepathie", json!({"telepathie": {"x": 1}}))
        ),
    )
    .unwrap();

    let mut reader = TraceReader::open(&pfad);
    let events = reader.read_new().unwrap().events;
    assert_eq!(events.len(), 1);
    let json = serde_json::to_value(&events[0]).unwrap();
    assert!(
        json["data"]["unbekannt"]["telepathie"]["x"] == 1,
        "Rohform fehlt: {json}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------- Projektionen

/// Die Agenten-Liste entsteht allein aus den `source`-Tags — Haupt-Agent
/// zuerst, dann Sub-Agenten, dann Schwarm-Mitglieder.
#[test]
fn agenten_werden_aus_den_source_tags_gruppiert() {
    let dir = tmp("agenten");
    let (state, _) = gelesen(&dir);

    let agenten = state.agents();
    let ids: Vec<&str> = agenten.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, vec!["", "explorer:Wien", "coder"]);

    let haupt = &agenten[0];
    assert_eq!(haupt.label, "(Haupt-Agent)");
    assert_eq!(haupt.steps, 1);
    assert_eq!(haupt.tool_calls, 1);
    assert_eq!(haupt.status, "fertig", "das done-Ereignis schließt ihn ab");
    assert_eq!(agenten[1].status, "läuft", "der Sub-Agent hat kein done");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Verlauf eines Agenten enthält genau dessen Ereignisse.
#[test]
fn verlauf_enthaelt_nur_die_ereignisse_eines_agenten() {
    let dir = tmp("verlauf");
    let (state, _) = gelesen(&dir);

    let verlauf = state.history("explorer:Wien");
    assert_eq!(verlauf.len(), 1);
    assert_eq!(verlauf[0]["seq"], 4);
    // Das Label kommt vom Server, damit es der Browser nicht ein zweites Mal
    // formulieren muss (dieselben Worte wie in der Zeitleiste).
    assert_eq!(verlauf[0]["label"], "grep({})");
    assert_eq!(state.history("").len(), 6);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Kontext des Haupt-Agenten kommt aus den `context_snapshot`-Datensätzen;
/// für alle anderen wird er REKONSTRUIERT und auch so ausgewiesen.
#[test]
fn kontext_kommt_aus_den_snapshots_und_sonst_rekonstruiert() {
    let dir = tmp("kontext");
    let (state, _) = gelesen(&dir);

    let haupt = state.context("");
    assert!(!haupt.rekonstruiert);
    assert_eq!(haupt.messages.len(), 2);
    assert_eq!(haupt.messages[0]["role"], "system");
    assert_eq!(haupt.report.as_ref().unwrap()["total"], 10);

    let sub = state.context("explorer:Wien");
    assert!(
        sub.rekonstruiert,
        "ohne Snapshot bleibt nur die Rekonstruktion"
    );
    assert!(sub.report.is_none());
    assert_eq!(sub.messages.len(), 1, "der eine Tool-Aufruf");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Seit der Agent-Kern den Kontext-Datensatz selbst auf den Bus legt, hat auch
/// ein SUB-AGENT einen — und dann muss der Betrachter ihn nehmen statt zu
/// rekonstruieren. Der Unterschied ist nicht kosmetisch: die Rekonstruktion aus
/// dem Ereignisstrom kennt weder den System-Prompt noch Verdichtungen, also
/// genau das, wonach man beim Debuggen sucht.
#[test]
fn ein_sub_agent_mit_eigenem_datensatz_wird_nicht_rekonstruiert() {
    let dir = tmp("kontext-subagent");
    let pfad = dir.join("trace-1-1.jsonl");
    beispiel_trace(&pfad);
    // Der Sub-Agent meldet seinen Kontext nach — wie es `run_on_bus` tut.
    let nachtrag = zeile(
        9,
        "explorer:Wien",
        "structured",
        json!({"structured": {"kind": "context_snapshot", "payload": {
            "messages_from": 0,
            "messages_total": 2,
            "messages": [
                {"role": "system", "content": "SUB-SYSTEM"},
                {"role": "assistant", "content": "SUB-ANTWORT"}
            ],
            "report": {"segments": [{"label": "System-Prompt", "tokens": 7, "count": 1, "note": null}],
                       "total": 7, "budget": 4000, "managed": false}
        }}}),
    );
    let mut datei = std::fs::OpenOptions::new()
        .append(true)
        .open(&pfad)
        .unwrap();
    use std::io::Write;
    writeln!(datei, "{nachtrag}").unwrap();
    drop(datei);

    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let sub = state.context("explorer:Wien");
    assert!(
        !sub.rekonstruiert,
        "der eigene Datensatz wurde ignoriert und stattdessen rekonstruiert"
    );
    assert_eq!(sub.messages.len(), 2);
    assert_eq!(sub.messages[0]["content"], "SUB-SYSTEM");
    assert_eq!(sub.report.as_ref().unwrap()["total"], 7);

    // Der Haupt-Agent bleibt davon unberührt.
    assert_eq!(state.context("").messages.len(), 2);
    assert_eq!(state.context("").messages[1]["content"], "Frage");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Mehrere Schnappschüsse werden zusammengesetzt: `messages_from` sagt, ab
/// welchem Index die Nachrichten gelten — `0` ersetzt den ganzen Stand.
#[test]
fn kontext_setzt_mehrere_snapshots_zusammen() {
    let dir = tmp("kontext2");
    let pfad = dir.join("t.jsonl");
    let schnappschuss = |seq: u64, from: usize, msgs: Value| {
        zeile(
            seq,
            "",
            "structured",
            json!({"structured": {"kind": "context_snapshot", "payload": {
                "messages_from": from, "messages_total": 0, "messages": msgs, "report": null
            }}}),
        )
    };
    std::fs::write(
        &pfad,
        format!(
            "{}\n{}\n{}\n",
            schnappschuss(1, 0, json!([{"role": "system"}, {"role": "user"}])),
            schnappschuss(2, 2, json!([{"role": "assistant"}])),
            schnappschuss(3, 0, json!([{"role": "system"}])),
        ),
    )
    .unwrap();

    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);
    let k = state.context("");
    assert_eq!(
        k.messages.len(),
        1,
        "der letzte Datensatz mit from=0 ersetzt alles"
    );
    assert_eq!(k.messages[0]["role"], "system");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Die Tool-Schemas kommen nur bei Änderung mit — ein späterer Datensatz ohne
/// `tools` lässt den letzten Stand stehen, statt ihn zu löschen.
#[test]
fn tool_schemas_bleiben_ueber_datensaetze_ohne_tools_stehen() {
    let dir = tmp("kontext-tools");
    let pfad = dir.join("t.jsonl");
    let schema = json!([{"type": "function", "function": {"name": "read_file", "parameters": {}}}]);
    let zeilen = [
        zeile(
            1,
            "",
            "structured",
            json!({"structured": {"kind": "context_snapshot", "payload": {
                "messages_from": 0, "messages_total": 0, "messages": [], "report": null,
                "step": 1, "tools": schema
            }}}),
        ),
        zeile(
            2,
            "",
            "structured",
            json!({"structured": {"kind": "context_snapshot", "payload": {
                "messages_from": 0, "messages_total": 0, "messages": [], "report": null, "step": 2
            }}}),
        ),
    ];
    std::fs::write(&pfad, format!("{}\n", zeilen.join("\n"))).unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let k = state.context("");
    assert_eq!(k.step, Some(2));
    assert_eq!(
        k.tools.as_ref().unwrap()[0]["function"]["name"],
        "read_file"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Die Zeitreise: `context_bis` zeigt den Stand nach dem letzten Datensatz bis
/// zur gewählten Sequenznummer — die Zeitleiste (`verlauf`) bleibt dabei
/// vollständig, und ein Datensatz, der neu ab 0 schreibt, ist als
/// Verdichtung erkennbar.
#[test]
fn kontext_zeitreise_und_zeitleiste() {
    let dir = tmp("kontext-zeitreise");
    let pfad = dir.join("t.jsonl");
    let schnappschuss = |seq: u64, step: Option<u64>, from: usize, msgs: Value, total: u64| {
        let mut p = json!({
            "messages_from": from, "messages_total": from + msgs.as_array().unwrap().len(),
            "messages": msgs,
            "report": {"segments": [], "total": total, "budget": 1000, "managed": false}
        });
        if let Some(s) = step {
            p["step"] = json!(s);
        }
        zeile(
            seq,
            "",
            "structured",
            json!({"structured": {"kind": "context_snapshot", "payload": p}}),
        )
    };
    let zeilen = [
        schnappschuss(
            1,
            Some(1),
            0,
            json!([{"role": "system"}, {"role": "user", "content": "A"}]),
            100,
        ),
        zeile(
            2,
            "",
            "token_usage",
            json!({"token_usage": {"input_tokens": 120, "output_tokens": 5, "cached_input_tokens": 0}}),
        ),
        schnappschuss(
            3,
            Some(2),
            2,
            json!([{"role": "assistant", "content": "B"}]),
            900,
        ),
        // Verdichtung: der Verlauf kommt neu ab 0 und ist kürzer.
        schnappschuss(
            4,
            Some(3),
            0,
            json!([{"role": "system"}, {"role": "system", "content": "Zusammenfassung"}]),
            200,
        ),
        zeile(
            5,
            "",
            "structured",
            json!({"structured": {"kind": "ctx_events", "payload": {
                "step": 3,
                "events": [{"event_type": "watermark_crossed", "payload": {"level": "soft"}, "seq": 9}]
            }}}),
        ),
    ];
    std::fs::write(&pfad, format!("{}\n", zeilen.join("\n"))).unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    // Stand nach Schritt 2: drei Nachrichten, noch nicht verdichtet.
    let damals = state.context_bis("", Some(3));
    assert_eq!(damals.messages.len(), 3);
    assert_eq!(damals.step, Some(2));
    assert_eq!(damals.seq, Some(3));
    assert_eq!(damals.report.as_ref().unwrap()["total"], 900);
    // Die Zeitleiste zeigt trotzdem den ganzen Lauf.
    assert_eq!(damals.verlauf.len(), 3);

    let jetzt = state.context("");
    assert_eq!(jetzt.messages.len(), 2);
    assert_eq!(jetzt.messages[1]["content"], "Zusammenfassung");
    let neu: Vec<bool> = jetzt.verlauf.iter().map(|p| p.neu_geschrieben).collect();
    assert_eq!(
        neu,
        vec![false, false, true],
        "die Verdichtung ist nicht markiert"
    );
    assert_eq!(jetzt.usage.len(), 1);
    assert_eq!(jetzt.usage[0].input_tokens, 120);
    assert_eq!(jetzt.ctx_events.len(), 1);
    assert_eq!(jetzt.ctx_events[0]["event_type"], "watermark_crossed");
    assert_eq!(jetzt.ctx_events[0]["step"], 3);
    assert_eq!(jetzt.ctx_events[0]["seq"], 5);

    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------ Server

/// Eine minimale GET-Anfrage; gibt (Status, Rumpf) zurück.
fn get(port: u16, pfad: &str) -> (u16, String) {
    let mut strom = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        strom,
        "GET {pfad} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut antwort = String::new();
    strom.read_to_string(&mut antwort).unwrap();
    let status = antwort
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let rumpf = antwort.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, rumpf.to_string())
}

/// Wie [`get`], liefert aber den KOPF statt des Rumpfs — für Zusicherungen
/// über Header.
fn get_mit_kopf(port: u16, pfad: &str) -> (u16, String) {
    let mut strom = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        strom,
        "GET {pfad} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut antwort = String::new();
    strom.read_to_string(&mut antwort).unwrap();
    let status = antwort
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let kopf = antwort.split_once("\r\n\r\n").map(|(k, _)| k).unwrap_or("");
    (status, kopf.to_string())
}

/// Startet einen Server auf einem freien Port, der in einem eigenen Thread
/// bedient, bis der Testprozess endet. Bewusst OHNE Anfragezähler: eine feste
/// Anzahl müsste bei jeder neuen Zusicherung mitgezählt werden, und eine zu
/// kleine Zahl ließe den Test HÄNGEN statt zu scheitern.
fn server(dir: &Path) -> (u16, String) {
    let cfg = VizConfig {
        trace_dir: dir.to_path_buf(),
        trace_file: None,
        work_root: Some(dir.join("work")),
        graph_dir: Some(dir.join("graph")),
        port: 0,
    };
    let mut server = VizServer::bind(cfg).unwrap();
    assert!(
        server.is_loopback(),
        "der Server darf nur auf Loopback binden"
    );
    let port = server.port();
    let url = server.url();
    std::thread::spawn(move || while server.handle_one() {});
    (port, url)
}

/// Das Token aus der Start-URL.
fn token(url: &str) -> String {
    url.split_once("t=").unwrap().1.to_string()
}

/// Ohne Token gibt es nichts zu sehen — der Trace enthält unredigierte
/// Datei- und Shell-Inhalte.
#[test]
fn ohne_token_wird_abgewiesen() {
    let dir = tmp("token");
    beispiel_trace(&dir.join("trace-1-1.jsonl"));
    let (port, url) = server(&dir);

    assert_eq!(get(port, "/api/agents").0, 403, "ohne Token");
    assert_eq!(
        get(port, "/api/agents?t=falsch").0,
        403,
        "mit falschem Token"
    );
    assert_eq!(
        get(port, &format!("/api/agents?t={}", token(&url))).0,
        200,
        "mit dem richtigen Token"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Jeder Endpunkt liefert gültiges JSON — und die Inhalte stimmen mit den
/// Projektionen überein.
#[test]
fn jeder_endpunkt_liefert_gueltiges_json() {
    let dir = tmp("endpunkte");
    beispiel_trace(&dir.join("trace-1-1.jsonl"));
    let (port, url) = server(&dir);
    let t = token(&url);
    let hole = |pfad: &str| -> Value {
        let (status, rumpf) = get(port, &format!("{pfad}?t={t}"));
        assert_eq!(status, 200, "{pfad}: {rumpf}");
        serde_json::from_str(&rumpf).unwrap_or_else(|e| panic!("{pfad}: kein JSON ({e}): {rumpf}"))
    };

    let runs = hole("/api/runs");
    assert_eq!(runs["events"], 8);
    assert_eq!(runs["files"].as_array().unwrap().len(), 1);
    assert_eq!(runs["last_seq"], 8);

    assert_eq!(hole("/api/agents")["agents"].as_array().unwrap().len(), 3);
    assert_eq!(
        hole("/api/agents//history")["events"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    assert_eq!(hole("/api/agents//context")["rekonstruiert"], false);
    assert_eq!(
        hole("/api/timeline")["entries"].as_array().unwrap().len(),
        8
    );
    assert_eq!(hole("/api/events")["events"].as_array().unwrap().len(), 8);

    // Unbekannter Pfad: 404 mit JSON-Fehler statt HTML oder leerem Rumpf.
    let (status, rumpf) = get(port, &format!("/api/gibtsnicht?t={t}"));
    assert_eq!(status, 404);
    assert!(serde_json::from_str::<Value>(&rumpf).unwrap()["error"].is_string());

    let _ = std::fs::remove_dir_all(&dir);
}

/// `since` liefert wirklich nur das Neue — die Naht, auf der die Live-Ansicht
/// steht.
#[test]
fn events_since_liefert_nur_neues() {
    let dir = tmp("since");
    beispiel_trace(&dir.join("trace-1-1.jsonl"));
    let (port, url) = server(&dir);
    let (status, rumpf) = get(port, &format!("/api/events?since=6&t={}", token(&url)));
    assert_eq!(status, 200);
    let daten: Value = serde_json::from_str(&rumpf).unwrap();
    let seqs: Vec<u64> = daten["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, vec![7, 8]);
    assert_eq!(daten["last_seq"], 8);
    // Der Nachschub hat DIESELBE Form wie der Verlauf (inklusive `label`) — der
    // Browser hängt ihn direkt an, statt die Ansicht neu zu bauen.
    assert_eq!(daten["events"][0]["label"], "fertig");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Die Startseite ist EIN Dokument — Stil und Skript stecken darin, sonst
/// trügen die Folge-Requests das Token nicht mit.
#[test]
fn startseite_ist_ein_dokument_mit_stil_und_skript() {
    let dir = tmp("seite");
    let (port, url) = server(&dir);
    let (status, rumpf) = get(port, &format!("/?t={}", token(&url)));
    assert_eq!(status, 200);
    assert!(rumpf.contains("<title>agentkit viz</title>"));
    assert!(rumpf.contains("--akzent"), "CSS fehlt");
    assert!(rumpf.contains("const TOKEN"), "JS fehlt");
    assert!(!rumpf.contains("{{STYLE}}"), "Platzhalter nicht ersetzt");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Betrachter darf VOR dem ersten Lauf starten: kein Trace-Verzeichnis,
/// keine Datei — trotzdem gültige, leere Antworten.
#[test]
fn ohne_trace_datei_antwortet_der_server_leer() {
    let dir = tmp("leer");
    let (port, url) = server(&dir.join("gibtsnicht"));
    let t = token(&url);

    let (status, rumpf) = get(port, &format!("/api/runs?t={t}"));
    assert_eq!(status, 200);
    let runs: Value = serde_json::from_str(&rumpf).unwrap();
    assert_eq!(runs["events"], 0);
    assert!(runs["active"].is_null());

    let (status, rumpf) = get(port, &format!("/api/agents?t={t}"));
    assert_eq!(status, 200);
    assert!(serde_json::from_str::<Value>(&rumpf).unwrap()["agents"]
        .as_array()
        .unwrap()
        .is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein Projektname ist ein Verzeichnisname, kein Pfad — sonst wäre
/// `/api/work/..%2F..` ein Leseloch in beliebige Verzeichnisse.
#[test]
#[cfg(feature = "work")]
fn work_weist_pfad_ausbrueche_ab() {
    let dir = tmp("workpfad");
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let (port, url) = server(&dir);
    let t = token(&url);

    assert_eq!(get(port, &format!("/api/work/..?t={t}")).0, 400);
    assert_eq!(get(port, &format!("/api/work/..%2Fetc?t={t}")).0, 400);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Wird die Datei KÜRZER (gekürzt oder ersetzt), fängt der Leser von vorn an
/// und sagt es — sonst hängte der Aufrufer den kompletten Inhalt ein zweites
/// Mal an seinen alten Zustand.
#[test]
fn gekuerzte_datei_meldet_den_neuanfang() {
    let dir = tmp("neuanfang");
    let pfad = dir.join("t.jsonl");
    let a = zeile(1, "", "step", json!({"step": {"step": 1}}));
    let b = zeile(2, "", "done", json!("done"));
    std::fs::write(&pfad, format!("{a}\n{b}\n")).unwrap();

    let mut reader = TraceReader::open(&pfad);
    let erst = reader.read_new().unwrap();
    assert_eq!(erst.events.len(), 2);
    assert!(!erst.neu_begonnen);

    // Ein neuer, kürzerer Lauf unter demselben Namen.
    std::fs::write(&pfad, format!("{a}\n")).unwrap();
    let dann = reader.read_new().unwrap();
    assert!(dann.neu_begonnen, "der Neuanfang muss gemeldet werden");
    assert_eq!(
        dann.events.len(),
        1,
        "und der ganze Inhalt kommen, nicht ein Rest"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Nach einem Neuanfang darf der Server nichts doppelt zeigen.
#[test]
fn server_wirft_den_zustand_bei_einem_neuanfang_weg() {
    let dir = tmp("neuanfang_server");
    let pfad = dir.join("trace-1-1.jsonl");
    beispiel_trace(&pfad);
    let (port, url) = server(&dir);
    let t = token(&url);

    let vorher: Value = serde_json::from_str(&get(port, &format!("/api/runs?t={t}")).1).unwrap();
    assert_eq!(vorher["events"], 8);

    // Dieselbe Datei, aber kürzer — wie ein neuer Lauf unter gleichem Namen.
    std::fs::write(
        &pfad,
        format!("{}\n", zeile(1, "", "step", json!({"step": {"step": 1}}))),
    )
    .unwrap();
    let nachher: Value = serde_json::from_str(&get(port, &format!("/api/runs?t={t}")).1).unwrap();
    assert_eq!(
        nachher["events"], 1,
        "nicht 9: der alte Zustand muss weg sein"
    );
    assert_eq!(nachher["last_seq"], 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Laufen zwei Agenten im selben Verzeichnis, darf der Server die Datei NICHT
/// von sich aus wechseln — sonst sähe der Nutzer im Sekundentakt abwechselnd
/// den einen und den anderen Lauf. Gewechselt wird nur über `run=`.
#[test]
fn der_server_wechselt_die_datei_nicht_von_selbst() {
    let dir = tmp("zweilaeufe");
    let alt = dir.join("trace-1-1.jsonl");
    beispiel_trace(&alt);
    let (port, url) = server(&dir);
    let t = token(&url);

    let erst: Value = serde_json::from_str(&get(port, &format!("/api/runs?t={t}")).1).unwrap();
    assert_eq!(erst["events"], 8);

    // Ein zweiter, JÜNGERER Lauf im selben Verzeichnis.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(
        dir.join("trace-2-2.jsonl"),
        format!("{}\n", zeile(1, "", "step", json!({"step": {"step": 1}}))),
    )
    .unwrap();

    let bleibt: Value = serde_json::from_str(&get(port, &format!("/api/runs?t={t}")).1).unwrap();
    assert_eq!(bleibt["events"], 8, "die gewählte Datei bleibt gewählt");
    assert_eq!(
        bleibt["files"].as_array().unwrap().len(),
        2,
        "beide stehen zur Auswahl"
    );

    // Erst der ausdrückliche Wunsch schaltet um.
    let gewaehlt: Value =
        serde_json::from_str(&get(port, &format!("/api/runs?run=trace-2-2.jsonl&t={t}")).1)
            .unwrap();
    assert_eq!(gewaehlt["events"], 1);

    // Ein Pfad statt eines Dateinamens wird ignoriert (kein Leseloch).
    let (status, rumpf) = get(port, &format!("/api/runs?run=..%2Fgeheim.jsonl&t={t}"));
    assert_eq!(status, 200);
    let unveraendert: Value = serde_json::from_str(&rumpf).unwrap();
    assert_eq!(
        unveraendert["events"], 1,
        "der Ausbruchsversuch ändert nichts"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein unbekanntes Zeilenformat ist ein harter Fehler — aber `/api/runs` muss
/// trotzdem antworten: es ist der Endpunkt, der erklärt, was los ist, und über
/// den der Nutzer eine andere Datei wählen kann.
#[test]
fn ein_lesefehler_wuergt_api_runs_nicht_ab() {
    let dir = tmp("lesefehler");
    std::fs::write(
        dir.join("trace-1-1.jsonl"),
        "{\"schema_version\":\"99\",\"seq\":1,\"at_ms\":1,\"etype\":\"step\",\"data\":\"done\"}\n",
    )
    .unwrap();
    let (port, url) = server(&dir);
    let t = token(&url);

    let (status, rumpf) = get(port, &format!("/api/runs?t={t}"));
    assert_eq!(status, 200, "runs muss antworten: {rumpf}");
    let runs: Value = serde_json::from_str(&rumpf).unwrap();
    assert!(
        runs["error"].as_str().unwrap_or("").contains("99"),
        "der Grund gehört in die Antwort: {runs}"
    );

    // Die Datenendpunkte schweigen dagegen — halbe Daten wären schlimmer.
    assert_eq!(get(port, &format!("/api/agents?t={t}")).0, 500);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `percent_decode` läuft VOR der Token-Prüfung über jeden Query-Namen — eine
/// Panik dort risse den einfädigen Server mit. Nicht-ASCII hinter einem `%`
/// darf deshalb nicht in einen Slice auf Byte-Indizes laufen.
#[test]
fn percent_decode_paniert_nicht_an_zeichengrenzen() {
    use agentkit_viz::api::percent_decode;
    assert_eq!(percent_decode("%aä"), "%aä");
    assert_eq!(percent_decode("%€"), "%€");
    assert_eq!(percent_decode("%"), "%");
    assert_eq!(percent_decode("%2F"), "/");
    assert_eq!(percent_decode("a+b"), "a b");
}

/// Ein Projektname ist ein Verzeichnisname — auch ein blankes Laufwerk (`C:`)
/// ist keiner: unter Windows ersetzt es beim `join` den ganzen Pfad.
#[test]
#[cfg(feature = "work")]
fn work_weist_ein_laufwerk_als_projektnamen_ab() {
    let dir = tmp("workdrive");
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let (port, url) = server(&dir);
    let t = token(&url);
    assert_eq!(get(port, &format!("/api/work/C:?t={t}")).0, 400);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Die Namen, die `agentkit::trace` vergibt, müssen als `run=`-Parameter
/// durchkommen — sonst wäre die Lauf-Auswahl im Browser wirkungslos, ohne dass
/// es jemand merkt. Und alles, was ein Pfad sein könnte, darf es nicht.
#[test]
fn trace_dateinamen_sind_gueltige_run_parameter() {
    use agentkit_viz::server::ist_dateiname;
    assert!(ist_dateiname("trace-23708-1785485762147.jsonl"));
    assert!(!ist_dateiname("a/b.jsonl"));
    assert!(!ist_dateiname(r"a\b.jsonl"));
    assert!(!ist_dateiname(".."));
    assert!(!ist_dateiname("C:"));
    assert!(!ist_dateiname(""));
}

/// Ein Graph liegt in zwei verschiedenen Ablagen: neben dem Task
/// (`<task>/graph`, ein Graph je Task) oder eine Ebene höher beim ganzen Lauf
/// (`<lauf>/graph`, der geteilte). Der Betrachter muss beide finden — und bei
/// beidem den NÄHEREN nehmen, denn das ist der, den der Task gesehen hat.
#[test]
fn der_graph_der_sitzung_wird_auch_eine_ebene_hoeher_gefunden() {
    let dir = tmp("graphablage");
    let geteilt = dir.join("lauf/graph");
    let task_a = dir.join("lauf/task-a/trace");
    let task_b = dir.join("lauf/task-b/trace");
    let eigener = dir.join("lauf/task-b/graph");
    for d in [&geteilt, &task_a, &task_b, &eigener] {
        std::fs::create_dir_all(d).unwrap();
    }
    beispiel_trace(&task_a.join("trace-1-1.jsonl"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    beispiel_trace(&task_b.join("trace-2-2.jsonl"));

    let (port, url) = server(&dir);
    let t = token(&url);
    // task-b hat einen eigenen Graphen — der gewinnt.
    let b: Value = serde_json::from_str(
        &get(
            port,
            &format!("/api/runs?run=lauf%2Ftask-b%2Ftrace%2Ftrace-2-2.jsonl&t={t}"),
        )
        .1,
    )
    .unwrap();
    assert_eq!(b["events"], 8);
    let (status_b, _) = get(
        port,
        &format!("/api/graph?run=lauf%2Ftask-b%2Ftrace%2Ftrace-2-2.jsonl&t={t}"),
    );
    assert_ne!(status_b, 404, "task-b hat einen eigenen Graphen");

    // task-a hat keinen — dann gilt der geteilte des Laufs, eine Ebene höher.
    let (status_a, rumpf_a) = get(
        port,
        &format!("/api/graph?run=lauf%2Ftask-a%2Ftrace%2Ftrace-1-1.jsonl&t={t}"),
    );
    assert_ne!(
        status_a, 404,
        "der geteilte Graph des Laufs muss gefunden werden: {rumpf_a}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Normalfall im Benchmark-Betrieb: EIN Graph für alle Läufe, ganz oben in
/// der Ergebniswurzel. Von der Trace-Datei eines Tasks aus liegt er vier
/// Ebenen höher (`<wurzel>/<benchmark>/<lauf>/<task>/trace/…`) — wer nur drei
/// sucht, findet ihn nicht und zeigt einen leeren Reiter.
#[test]
fn der_laufuebergreifende_graph_wird_auch_ganz_oben_gefunden() {
    let dir = tmp("globalergraph");
    let global = dir.join("graph");
    let task = dir.join("swebench/lauf-1/django__django-1/trace");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&task).unwrap();
    beispiel_trace(&task.join("trace-1-1.jsonl"));

    let (port, url) = server(&dir);
    let t = token(&url);
    let (status, rumpf) = get(
        port,
        &format!(
            "/api/graph?run=swebench%2Flauf-1%2Fdjango__django-1%2Ftrace%2Ftrace-1-1.jsonl&t={t}"
        ),
    );
    assert_ne!(status, 404, "der Graph der Ergebniswurzel fehlt: {rumpf}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Default von `--work` hängt am Startverzeichnis des BETRACHTERS. Zeigt
/// `--trace` auf einen fremden Baum (Benchmark-Ergebnisse), darf er NICHT
/// greifen — sonst bekommt eine Benchmark-Sitzung die Work-Projekte des
/// Verzeichnisses untergeschoben, in dem der Betrachter zufällig gestartet
/// wurde. Das sah aus wie Daten dieser Sitzung und war keine.
#[test]
fn der_work_default_greift_nur_beim_voreingestellten_trace() {
    use agentkit_viz::server::{default_trace_dir, work_default_passt};
    assert!(
        work_default_passt(&default_trace_dir("."), "."),
        "der gewöhnliche Fall: beide voreingestellt"
    );
    assert!(
        !work_default_passt(Path::new("D:/bench/results"), "."),
        "fremder Ergebnisbaum: kein Work-Default"
    );
}

/// Ein Sitzungsname darf ein relativer Pfad sein — aber ausschließlich einer,
/// der unterhalb der Wurzel bleibt. Er kommt aus der Adresszeile.
#[test]
fn sitzungspfade_lassen_keinen_ausbruch_zu() {
    use agentkit_viz::server::ist_sitzungspfad;
    assert!(ist_sitzungspfad("trace-23708-1785485762147.jsonl"));
    assert!(ist_sitzungspfad(
        "polyglot/poly-1/agent/trace/trace-1-1.jsonl"
    ));
    assert!(!ist_sitzungspfad("../geheim.jsonl"));
    assert!(!ist_sitzungspfad("a/../../geheim.jsonl"));
    assert!(
        !ist_sitzungspfad("/etc/passwd"),
        "absolut: leeres erstes Segment"
    );
    assert!(!ist_sitzungspfad("a//b.jsonl"), "leeres Segment");
    assert!(!ist_sitzungspfad(r"a\b.jsonl"));
    assert!(!ist_sitzungspfad("C:/geheim.jsonl"));
    assert!(!ist_sitzungspfad(""));
}

/// Ein Benchmark schreibt den Trace dorthin, wo die übrigen Artefakte des Tasks
/// liegen: ein Verzeichnis je Task, tief im Ergebnisbaum. Findet der Betrachter
/// die nicht, ist er im Benchmark-Betrieb blind — genau dann, wenn man ihn
/// braucht. Der relative Pfad ist dabei Name UND Kennung.
#[test]
fn sitzungen_werden_rekursiv_gefunden_und_ueber_ihren_pfad_gewaehlt() {
    let dir = tmp("ergebnisbaum");
    let a = dir.join("polyglot/poly-1/polyglot_python_beer-song__ab12/agent/trace");
    let b = dir.join("swebench/swe-1/django__django-11099/trace");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    beispiel_trace(&a.join("trace-1-1.jsonl"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(
        b.join("trace-2-2.jsonl"),
        format!("{}\n", zeile(1, "", "step", json!({"step": {"step": 1}}))),
    )
    .unwrap();

    // Im selben Baum liegen fremde `.jsonl` — die SWE-bench-Predictions. Sie
    // als Sitzung anzubieten hieße, eine Ansicht mit null Ereignissen
    // unterzuschieben; die Endung allein taugt deshalb nicht als Filter.
    std::fs::write(
        dir.join("swebench/swe-1/preds.jsonl"),
        "{\"instance_id\":\"x\"}\n",
    )
    .unwrap();

    let (port, url) = server(&dir);
    let t = token(&url);
    let runs: Value = serde_json::from_str(&get(port, &format!("/api/runs?t={t}")).1).unwrap();
    let mut namen: Vec<&str> = runs["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    namen.sort();
    assert_eq!(
        namen,
        vec![
            "polyglot/poly-1/polyglot_python_beer-song__ab12/agent/trace/trace-1-1.jsonl",
            "swebench/swe-1/django__django-11099/trace/trace-2-2.jsonl",
        ],
        "beide Sitzungen stehen zur Auswahl — mit `/` getrennt, auch unter Windows"
    );
    // Die jüngste ist gewählt, und ihr Name ist der relative Pfad.
    assert_eq!(
        runs["active_name"],
        "swebench/swe-1/django__django-11099/trace/trace-2-2.jsonl"
    );
    assert_eq!(runs["events"], 1);

    // Derselbe Name schaltet als `run=` auf die andere Sitzung um.
    let gewaehlt: Value = serde_json::from_str(
        &get(
            port,
            &format!("/api/runs?run=polyglot%2Fpoly-1%2Fpolyglot_python_beer-song__ab12%2Fagent%2Ftrace%2Ftrace-1-1.jsonl&t={t}"),
        )
        .1,
    )
    .unwrap();
    assert_eq!(gewaehlt["events"], 8, "die gewählte Sitzung wird gelesen");

    let _ = std::fs::remove_dir_all(&dir);
}

// --------------------------------------------------------------- Schwarm

/// Ein kleiner Schwarm-Lauf im Trace: eine Zustellung, eine abgelehnte, ein
/// Vorschlag, eine Zustimmung, eine Ablehnung — und das Ergebnis.
fn schwarm_trace(pfad: &Path) {
    let ereignis = |seq: u64, source: &str, payload: Value| {
        zeile(
            seq,
            source,
            "structured",
            json!({"structured": {"kind": "swarm_event", "payload": payload}}),
        )
    };
    let nachricht = |id: &str, from: &str, to: Value, kind: &str, inhalt: &str, corr: Value| {
        json!({
            "id": id, "swarm_id": "s1", "from": from, "to": to, "kind": kind,
            "content": inhalt, "reply_to": null, "correlation_id": corr,
            "created_at": 1_700_000_000_000u64, "hop_count": 0
        })
    };
    let zeilen = [
        ereignis(1, "a", json!({"actor_started": {"agent": "a"}})),
        ereignis(2, "b", json!({"actor_started": {"agent": "b"}})),
        ereignis(
            3,
            "a",
            json!({"message_queued": {"message":
                nachricht("msg-1", "a", json!({"agent": "b"}), "request", "Wie steht es?", Value::Null)}}),
        ),
        ereignis(
            4,
            "b",
            json!({"message_rejected": {
                "message": nachricht("msg-2", "b", json!({"agent": "a"}), "reply", "voll", Value::Null),
                "result": "mailbox_full"}}),
        ),
        ereignis(
            5,
            "a",
            json!({"proposal_created": {"message":
                nachricht("msg-3", "a", json!("broadcast"), "proposal", "Befund X", Value::Null)}}),
        ),
        ereignis(
            6,
            "b",
            json!({"vote_submitted": {"message": nachricht(
                "msg-4", "b", json!("broadcast"), "vote",
                "{\"zustimmung\":true,\"kommentar\":null}", json!("msg-3"))}}),
        ),
        ereignis(
            7,
            "c",
            json!({"vote_submitted": {"message": nachricht(
                "msg-5", "c", json!("broadcast"), "vote",
                "{\"zustimmung\":false,\"kommentar\":\"zu früh\"}", json!("msg-3"))}}),
        ),
        zeile(
            8,
            "",
            "structured",
            json!({"structured": {"kind": "swarm_result", "payload": {
                "reason": {"consensus": {"proposal": nachricht("msg-3", "a", json!("broadcast"), "proposal", "Befund X", Value::Null), "approvals": 1}},
                "messages_sent": 3,
                "dead_letters": [],
                "turns": {"a": 2, "b": 1},
                "proposals": [{"id": "msg-3", "from": "a", "approvals": ["b"], "accepted": true}],
                "required_approvals": 1
            }}}),
        ),
    ];
    std::fs::write(pfad, format!("{}\n", zeilen.join("\n"))).unwrap();
}

/// Die Schwarm-Sicht entsteht allein aus den `swarm_event`-Datensätzen — genau
/// das, was vor Phase 1 in der platten Textzeile verloren ging.
#[test]
fn schwarm_sicht_kennt_verkehr_abstimmung_und_dead_letters() {
    let dir = tmp("schwarm");
    let pfad = dir.join("trace-1-1.jsonl");
    schwarm_trace(&pfad);
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let s = state.swarm();
    // Spalten: auch ein Mitglied, das nur abgestimmt hat, gehört dazu.
    assert_eq!(s.members, vec!["a", "b", "c"]);

    // Der Verkehr, mit Absender, Empfänger und Art.
    assert_eq!(s.messages.len(), 2);
    let erste = &s.messages[0];
    assert_eq!(
        (erste.from.as_str(), erste.to.as_str(), erste.kind.as_str()),
        ("a", "b", "request")
    );
    assert!(erste.delivered);
    let zweite = &s.messages[1];
    assert!(!zweite.delivered);
    assert_eq!(zweite.reason.as_deref(), Some("mailbox_full"));

    // Die Abstimmung — inklusive der ABLEHNUNG, die in keinem Ergebnis steht.
    assert_eq!(s.proposals.len(), 1);
    let p = &s.proposals[0];
    assert_eq!(p.id, "msg-3");
    assert_eq!(p.from, "a");
    assert_eq!(p.approvals, vec!["b"]);
    assert_eq!(
        p.rejections,
        vec!["c"],
        "wer abgelehnt hat, ist der interessante Teil"
    );
    assert!(p.accepted, "das Ergebnis trägt die Annahme nach");

    // Dead Letters: die abgelehnte Zustellung.
    assert_eq!(s.dead_letters.len(), 1);
    assert_eq!(s.dead_letters[0].reason, "mailbox_full");

    assert_eq!(s.results.len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The board in its latest state, and results submitted without a vote. The
/// swarms of a tree overlap and each numbers its messages and entries from 1.
#[test]
fn a_tree_shows_boards_and_parts_of_each_swarm() {
    let dir = tmp("swarm_tree");
    let path = dir.join("trace-1-1.jsonl");
    let line = |seq: u64, swarm: i64, kind: &str, payload: Value| {
        let mut line: Value = serde_json::from_str(&zeile(
            seq,
            "",
            "structured",
            json!({"structured": {"kind": kind, "payload": payload}}),
        ))
        .unwrap();
        line["task_id"] = json!(swarm);
        line.to_string()
    };
    let entry = |swarm, seq, revision: u64, status: &str, owner: Value| {
        let entry = json!({"id": "b-1", "kind": "task", "author": "lead", "text": "t",
            "status": status, "owner": owner, "result": null, "changed_by": "lead", "revision": revision});
        line(
            seq,
            swarm,
            "swarm_event",
            json!({"board_changed": {"entry": entry}}),
        )
    };
    let part = |seq, swarm: i64, from: &str| {
        let message = json!({"id": "msg-2", "swarm_id": format!("swarm-{swarm}"), "from": from,
            "to": "broadcast", "kind": "proposal", "content": from, "created_at": 1});
        line(
            seq,
            swarm,
            "swarm_event",
            json!({"result_submitted": {"message": message}}),
        )
    };
    let lines = [
        entry(1, 1, 2, "taken", json!("w")),
        entry(2, 2, 1, "open", Value::Null),
        // Published late: the claim was faster.
        entry(1, 3, 1, "open", Value::Null),
        part(4, 1, "lead"),
        part(5, 2, "lead"),
        line(
            6,
            2,
            "swarm_result",
            json!({"reason": {"collected": {"parts": []}}, "dead_letters": [], "policy": "collect",
                "proposals": [{"id": "msg-2", "from": "lead", "approvals": [], "accepted": true}]}),
        ),
    ];
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    let mut reader = TraceReader::open(&path);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let s = state.swarm();
    let board: Vec<_> = s
        .board
        .iter()
        .map(|b| (b.swarm, b.status.as_str(), b.owner.as_deref()))
        .collect();
    assert_eq!(board, [(1, "taken", Some("w")), (2, "open", None)]);
    let parts: Vec<_> = s
        .proposals
        .iter()
        .map(|p| (p.from.as_str(), p.accepted))
        .collect();
    assert_eq!(parts, [("lead", false), ("lead", true)]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ohne Schwarm im Trace ist die Sicht leer statt kaputt.
#[test]
fn ohne_schwarm_ist_die_sicht_leer() {
    let dir = tmp("kein_schwarm");
    let (state, _) = gelesen(&dir);
    let s = state.swarm();
    // Der Beispiel-Trace enthält ein `swarm_event` eines Mitglieds ohne
    // Nachrichten — Spalten ja, Verkehr nein.
    assert!(s.messages.is_empty());
    assert!(s.proposals.is_empty());
    assert!(s.results.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `swarm_completed` als Ablehnungsgrund ist KEIN Verlust: ein Mitglied, das
/// seinen Turn zu Ende bringt, während der Konsens schon steht, hat nichts
/// falsch gemacht. Als „unzustellbar" gezeigt, sähe ein sauberer Abschluss wie
/// eine Panne aus.
#[test]
fn abschluss_bedingte_ablehnung_ist_kein_dead_letter() {
    let dir = tmp("schwarm_abschluss");
    let pfad = dir.join("trace-1-1.jsonl");
    let nachricht = json!({
        "id": "msg-9", "swarm_id": "s1", "from": "b", "to": {"agent": "a"},
        "kind": "reply", "content": "zu spät", "reply_to": null,
        "correlation_id": null, "created_at": 1, "hop_count": 0
    });
    std::fs::write(
        &pfad,
        format!(
            "{}\n",
            zeile(
                1,
                "b",
                "structured",
                json!({"structured": {"kind": "swarm_event", "payload": {
                    "message_rejected": {"message": nachricht, "result": "swarm_completed"}}}}),
            )
        ),
    )
    .unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let s = state.swarm();
    assert!(
        s.dead_letters.is_empty(),
        "kein Verlust: {:?}",
        s.dead_letters
    );
    assert_eq!(s.messages.len(), 1, "echter Verkehr bleibt im Diagramm");
    assert!(!s.messages[0].delivered);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ruft ein Orchestrator das `swarm`-Tool zweimal auf, stehen ZWEI Ergebnisse
/// im Trace. Nur das letzte anzuwenden hieße, die Abstimmung des ersten Laufs
/// für immer als „offen" anzuzeigen.
#[test]
fn mehrere_schwarm_laeufe_bekommen_jeder_sein_ergebnis() {
    let dir = tmp("schwarm_zwei");
    let pfad = dir.join("trace-1-1.jsonl");
    let ergebnis = |seq: u64, pid: &str| {
        zeile(
            seq,
            "",
            "structured",
            json!({"structured": {"kind": "swarm_result", "payload": {
                "reason": "idle",
                "messages_sent": 1,
                "dead_letters": [],
                "turns": {},
                "proposals": [{"id": pid, "from": "a", "approvals": ["b"], "accepted": true}],
                "required_approvals": 1
            }}}),
        )
    };
    std::fs::write(
        &pfad,
        format!("{}\n{}\n", ergebnis(1, "msg-1"), ergebnis(2, "msg-2")),
    )
    .unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let s = state.swarm();
    assert_eq!(s.results.len(), 2);
    assert_eq!(s.proposals.len(), 2);
    assert!(
        s.proposals.iter().all(|p| p.accepted),
        "beide Läufe haben abgeschlossen: {:?}",
        s.proposals
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Fängt der Trace ERST NACH dem Vorschlag an, kennt nur das Ergebnis ihn —
/// die Stimmen aus dem Strom dürfen deswegen nicht verloren gehen.
#[test]
fn stimmen_ohne_bekannten_vorschlag_werden_nachgetragen() {
    let dir = tmp("schwarm_stimmen");
    let pfad = dir.join("trace-1-1.jsonl");
    let vote = |seq: u64, von: &str, ja: bool| {
        zeile(
            seq,
            von,
            "structured",
            json!({"structured": {"kind": "swarm_event", "payload": {"vote_submitted": {"message": {
                "id": format!("v{seq}"), "swarm_id": "s1", "from": von, "to": "broadcast",
                "kind": "vote", "content": json!({"zustimmung": ja}).to_string(),
                "reply_to": null, "correlation_id": "msg-1", "created_at": 1, "hop_count": 0
            }}}}}),
        )
    };
    let ergebnis = zeile(
        3,
        "",
        "structured",
        json!({"structured": {"kind": "swarm_result", "payload": {
            "reason": "idle", "messages_sent": 0, "dead_letters": [], "turns": {},
            "proposals": [{"id": "msg-1", "from": "a", "approvals": [], "accepted": false}],
            "required_approvals": 2
        }}}),
    );
    std::fs::write(
        &pfad,
        format!(
            "{}\n{}\n{ergebnis}\n",
            vote(1, "b", true),
            vote(2, "c", false)
        ),
    )
    .unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let s = state.swarm();
    assert_eq!(s.proposals.len(), 1);
    assert_eq!(s.proposals[0].approvals, vec!["b"]);
    assert_eq!(
        s.proposals[0].rejections,
        vec!["c"],
        "die Ablehnung steht in keinem Ergebnis — nur im Strom"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ----------------------------------------------------------------- Graph

/// Der Graph-Endpunkt liefert den vollständigen Export — Entities, Claims und
/// die Quellen, über die eine Anzeige die Provenance einer Kante auflöst.
#[test]
#[cfg(feature = "graph")]
fn graph_endpunkt_liefert_den_export() {
    use agentkit_graph::{ClaimDraft, GraphAccess, GraphStore, GraphWriteCommand, SourceDraft};

    let dir = tmp("graph");
    let graph_dir = dir.join("graph");
    {
        let store = GraphStore::open(&graph_dir).unwrap();
        let zugang = GraphAccess::session("tester", "ws", "run-1");
        store
            .submit(
                GraphWriteCommand::RecordClaim(ClaimDraft::new(
                    "Modul M",
                    "haengt_an",
                    "Modul N",
                    SourceDraft::new("tool_result").excerpt("cargo tree"),
                )),
                &zugang,
            )
            .unwrap();
    }
    let (port, url) = server(&dir);
    let (status, rumpf) = get(port, &format!("/api/graph?t={}", token(&url)));
    assert_eq!(status, 200, "{rumpf}");
    let g: Value = serde_json::from_str(&rumpf).unwrap();
    assert_eq!(g["entities"].as_array().unwrap().len(), 2);
    assert_eq!(g["claims"][0]["predicate"], "haengt_an");
    let quelle = g["claims"][0]["source_ids"][0].as_str().unwrap();
    assert!(
        g["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == quelle),
        "die Provenance muss auflösbar sein: {g}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ohne Graph-Verzeichnis antwortet der Endpunkt mit einem sprechenden 404
/// statt mit einem Absturz — und er legt nichts an.
#[test]
#[cfg(feature = "graph")]
fn graph_endpunkt_ohne_graph_ist_leer_statt_kaputt() {
    let dir = tmp("graph_leer");
    let (port, url) = server(&dir);
    let (status, rumpf) = get(port, &format!("/api/graph?t={}", token(&url)));
    assert_eq!(
        status, 200,
        "ein noch leerer Graph ist kein Fehler: {rumpf}"
    );
    let g: Value = serde_json::from_str(&rumpf).unwrap();
    assert!(g["entities"].as_array().unwrap().is_empty());
    assert!(!dir.join("graph").exists(), "der Lesepfad legt nichts an");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein Work-Lauf beschriftet seine Ereignisse mit `<item>#<versuch>`; der
/// Betrachter muss sie danach gruppieren, sonst erscheinen fünf Work Items als
/// EIN Agent.
#[test]
fn work_item_agenten_werden_je_item_gruppiert() {
    let dir = tmp("workagenten");
    let pfad = dir.join("trace-1-1.jsonl");
    let schritt = |seq: u64, source: &str| zeile(seq, source, "step", json!({"step": {"step": 1}}));
    std::fs::write(
        &pfad,
        format!(
            "{}\n{}\n{}\n",
            schritt(1, "W-1#1"),
            schritt(2, "W-2#1"),
            schritt(3, "W-2#1/explorer-a"),
        ),
    )
    .unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let agenten = state.agents();
    let ids: Vec<&str> = agenten.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, vec!["W-1#1", "W-2#1", "W-2#1/explorer-a"]);
    assert!(
        agenten
            .iter()
            .all(|a| a.kind == agentkit_viz::AgentKind::WorkItem),
        "auch das Schwarm-Mitglied gehört zu seinem Item: {agenten:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- Benchmarks

/// Der Benchmark-Reiter zeigt den ganzen Ergebnisbaum, nicht die gewählte
/// Sitzung: beide Treiber-Formen werden erkannt, das Ergebnis kommt aus dem,
/// was der Treiber gemessen hat, und jeder Task trägt den Sitzungsnamen, über
/// den man in seinen Verlauf springt.
#[test]
fn benchmark_laeufe_werden_erkannt_und_zusammengefasst() {
    let dir = tmp("benchmarks");
    // Ein SWE-bench-Lauf mit lokaler Auswertung.
    let swe = dir.join("swebench/lauf-1");
    let inst = swe.join("django__django-1/trace");
    std::fs::create_dir_all(&inst).unwrap();
    std::fs::create_dir_all(swe.join("django__django-1/work")).unwrap();
    std::fs::create_dir_all(swe.join("graph")).unwrap();
    beispiel_trace(&inst.join("trace-1-1.jsonl"));
    std::fs::write(
        swe.join("metadata.json"),
        r#"{"run_id":"lauf-1","model_name":"agentkit-test"}"#,
    )
    .unwrap();
    std::fs::write(
        swe.join("eval_local.json"),
        r#"{"total":1,"resolved":1,"results":[{"instance_id":"django__django-1","status":"resolved"}]}"#,
    )
    .unwrap();
    // Ein Harbor-Job.
    let job = dir.join("polyglot/job-1");
    std::fs::create_dir_all(job.join("polyglot_python_x__ab")).unwrap();
    std::fs::write(
        job.join("result.json"),
        r#"{"n_total_trials":1,"stats":{"evals":{"agentkit__aider-polyglot":
           {"reward_stats":{"reward":{"1.0":["polyglot_python_x__ab"]}}}}}}"#,
    )
    .unwrap();

    let (port, url) = server(&dir);
    let t = token(&url);
    let daten: Value =
        serde_json::from_str(&get(port, &format!("/api/benchmarks?t={t}")).1).unwrap();
    let runs = daten["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "beide Treiber-Formen: {daten}");

    let swe_lauf = runs.iter().find(|r| r["kind"] == "swebench").unwrap();
    assert_eq!(swe_lauf["name"], "swebench/lauf-1");
    assert_eq!(swe_lauf["summary"]["ok"], 1);
    assert_eq!(swe_lauf["summary"]["source"], "eval_local");
    let task = &swe_lauf["tasks"][0];
    assert_eq!(task["id"], "django__django-1");
    assert_eq!(
        task["status"], "resolved",
        "Status aus der lokalen Auswertung"
    );
    assert!(task["work"].as_bool().unwrap(), "Work-Projekt erkannt");
    assert_eq!(
        task["session"], "swebench/lauf-1/django__django-1/trace/trace-1-1.jsonl",
        "der Sitzungsname taugt direkt als run="
    );
    // `graph`/`work` sind KEINE Tasks — sonst stünden sie als Instanzen da.
    assert_eq!(swe_lauf["tasks"].as_array().unwrap().len(), 1);

    let harbor = runs.iter().find(|r| r["kind"] == "harbor").unwrap();
    assert_eq!(harbor["summary"]["ok"], 1);
    assert_eq!(harbor["summary"]["source"], "harbor");
    assert_eq!(harbor["tasks"][0]["status"], "reward 1.0");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Seite und API dürfen NICHT zwischengespeichert werden.
///
/// Stil und Skript stecken im Binary, die Adresse bleibt aber dieselbe: ohne
/// diesen Header liefert ein neu gebauter Betrachter eine neue Seite, die der
/// Browser gar nicht erst holt. Genau so ist ein neuer Reiter unsichtbar
/// geblieben — die schlimmste Sorte Fehler, weil nichts darauf hinweist.
#[test]
fn seite_und_api_werden_nicht_zwischengespeichert() {
    let dir = tmp("nocache");
    beispiel_trace(&dir.join("trace-1-1.jsonl"));
    let (port, url) = server(&dir);
    let t = token(&url);
    for pfad in [format!("/?t={t}"), format!("/api/runs?t={t}")] {
        let (status, kopf) = get_mit_kopf(port, &pfad);
        assert_eq!(status, 200, "{pfad}");
        assert!(
            kopf.to_lowercase().contains("cache-control: no-store"),
            "kein no-store für {pfad}:\n{kopf}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Beim LIVE-Zusehen richtet man den Betrachter auf das Lauf-Verzeichnis
/// selbst — nur dann greift er die erste Sitzung von allein auf. Der
/// Benchmark-Reiter muss den Lauf dann trotzdem finden; sonst steht dort
/// „keine Benchmark-Läufe", ausgerechnet während einer läuft.
#[test]
fn die_wurzel_selbst_darf_der_lauf_sein() {
    let dir = tmp("wurzellauf");
    let trace = dir.join("polyglot_python_x__ab/agent/trace");
    std::fs::create_dir_all(&trace).unwrap();
    beispiel_trace(&trace.join("trace-1-1.jsonl"));
    std::fs::write(
        dir.join("result.json"),
        r#"{"n_total_trials":1,"stats":{"evals":{"e":{"reward_stats":{"reward":{"1.0":["polyglot_python_x__ab"]}}}}}}"#,
    )
    .unwrap();

    let (port, url) = server(&dir);
    let t = token(&url);
    let daten: Value =
        serde_json::from_str(&get(port, &format!("/api/benchmarks?t={t}")).1).unwrap();
    let runs = daten["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "der Lauf IST die Wurzel: {daten}");
    assert_eq!(runs[0]["kind"], "harbor");
    assert_eq!(runs[0]["summary"]["ok"], 1);
    assert_eq!(runs[0]["tasks"][0]["id"], "polyglot_python_x__ab");
    assert!(
        runs[0]["tasks"][0]["session"]
            .as_str()
            .unwrap()
            .starts_with("polyglot_python_x__ab/"),
        "der Sitzungsname bleibt relativ zur Wurzel"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein harter Inhaltsfehler (fremdes Schema) rückt den Offset nicht vor. Ohne
/// Merker läse jede Anfrage — mehrere pro Sekunde — den ganzen Rest erneut.
/// Gelesen wird deshalb erst wieder, wenn die Datei sich in der LÄNGE ändert.
#[test]
fn inhaltsfehler_wird_bis_zum_wachstum_nicht_neu_gelesen() {
    let dir = tmp("fehlerstand");
    let pfad = dir.join("trace-1-1.jsonl");
    let fremd = zeile(1, "", "final", json!({"final": "x"}))
        .replace("\"schema_version\":\"1\"", "\"schema_version\":\"9\"");
    std::fs::write(&pfad, format!("{fremd}\n")).unwrap();
    let mut reader = TraceReader::open(&pfad);
    assert!(reader.read_new().is_err(), "fremdes Schema ist ein Fehler");

    // Gleiche Länge, anderer Inhalt: der Leser fasst die Datei nicht an und
    // meldet denselben Fehler — der Beweis, dass er nicht neu liest.
    let gleich_lang = "x".repeat(fremd.len());
    std::fs::write(&pfad, format!("{gleich_lang}\n")).unwrap();
    assert!(
        reader.read_new().is_err(),
        "unverändert lang: nicht neu gelesen"
    );

    // Wachstum: jetzt wird wieder gelesen.
    let gut = zeile(2, "", "final", json!({"final": "y"}));
    std::fs::write(&pfad, format!("{gleich_lang}\n{gut}\n")).unwrap();
    let nachschub = reader.read_new().expect("nach Wachstum neu gelesen");
    assert_eq!(nachschub.events.len(), 1);
    assert_eq!(reader.skipped(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Das Token steht in der URL: es darf nicht per `Referer` weiterwandern. Und
/// die Seite trägt eine CSP, deren Nonce zu Stil und Skript passt — sonst
/// bliebe sie leer.
#[test]
fn antworten_tragen_schutz_header() {
    let dir = tmp("header");
    let (port, url) = server(&dir);
    let t = token(&url);

    for pfad in [format!("/api/runs?t={t}"), "/api/runs".to_string()] {
        let (_, kopf) = get_mit_kopf(port, &pfad);
        let kopf = kopf.to_lowercase();
        assert!(
            kopf.contains("referrer-policy: no-referrer"),
            "{pfad}: {kopf}"
        );
        assert!(
            kopf.contains("x-content-type-options: nosniff"),
            "{pfad}: {kopf}"
        );
    }

    let (_, kopf) = get_mit_kopf(port, &format!("/?t={t}"));
    let nonce = kopf
        .split_once("'nonce-")
        .and_then(|(_, rest)| rest.split_once('\''))
        .map(|(n, _)| n.to_string())
        .expect("CSP mit Nonce");
    assert!(kopf.contains("default-src 'none'"), "{kopf}");
    assert!(kopf.contains("connect-src 'self'"), "{kopf}");
    let (_, rumpf) = get(port, &format!("/?t={t}"));
    assert!(!rumpf.contains("{{NONCE}}"), "Platzhalter nicht ersetzt");
    assert!(rumpf.contains("<script nonce=\"") && rumpf.contains("<style nonce=\""));
    // Je Antwort ein frischer Nonce.
    assert!(!rumpf.contains(&nonce), "Nonce wurde wiederverwendet");

    let _ = std::fs::remove_dir_all(&dir);
}

fn replace_trace(path: &Path, contents: &[u8]) {
    let next = path.with_extension("next");
    std::fs::write(&next, contents).unwrap();
    #[cfg(windows)]
    let created = std::fs::metadata(path).unwrap().created().unwrap();
    std::fs::rename(next, path).unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTimesExt;
        // Set this after the rename to avoid Windows file tunneling and
        // make the test independent of the filesystem's clock resolution.
        let earlier = created - std::time::Duration::from_secs(60);
        let times = std::fs::FileTimes::new().set_created(earlier);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(times)
            .unwrap();
    }
}

#[test]
fn same_size_replacement_restarts_once_and_keeps_appends_incremental() {
    let dir = tmp("replace_equal");
    let path = dir.join("trace-1.jsonl");
    let old = format!("bad\n{}\n", zeile(1, "", "done", json!("old")));
    let new = format!("   \n{}\n", zeile(2, "", "done", json!("new")));
    assert_eq!(old.len(), new.len());
    std::fs::write(&path, old).unwrap();
    let mut reader = TraceReader::open(&path);
    assert_eq!(reader.read_new().unwrap().events[0].seq, 1);
    assert_eq!(reader.skipped(), 1);

    replace_trace(&path, new.as_bytes());
    let replacement = reader.read_new().unwrap();
    assert!(replacement.neu_begonnen);
    assert_eq!(replacement.events.len(), 1);
    assert_eq!(replacement.events[0].seq, 2);
    assert_eq!(reader.skipped(), 0);

    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file, "{}", zeile(3, "", "done", json!("end"))).unwrap();
    drop(file);
    let appended = reader.read_new().unwrap();
    assert!(!appended.neu_begonnen);
    assert_eq!(appended.events.len(), 1);
    assert_eq!(appended.events[0].seq, 3);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn same_size_replacement_invalidates_cached_content_errors() {
    use agentkit_viz::TraceError;

    let dir = tmp("replace_error");
    let path = dir.join("trace-1.jsonl");
    let good = format!("{}\n", zeile(1, "", "done", json!("ok")));
    let wrong = good.replace("\"schema_version\":\"1\"", "\"schema_version\":\"9\"");
    std::fs::write(&path, wrong).unwrap();
    let mut reader = TraceReader::open(&path);
    let err = reader.read_new().unwrap_err();
    assert!(matches!(err, TraceError::Schema(_)));

    let mut invalid = good.as_bytes().to_vec();
    invalid[0] = 0xff;
    replace_trace(&path, &invalid);
    let err = reader.read_new().unwrap_err();
    assert!(matches!(err, TraceError::Io(_)));

    replace_trace(&path, good.as_bytes());
    assert_eq!(reader.read_new().unwrap().events[0].seq, 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restart_survives_an_error_until_the_next_successful_read() {
    let dir = tmp("replace_retry");
    let path = dir.join("trace-1.jsonl");
    let good = format!("{}\n", zeile(1, "", "done", json!("ok")));
    std::fs::write(&path, &good).unwrap();
    let mut reader = TraceReader::open(&path);
    assert_eq!(reader.read_new().unwrap().events.len(), 1);

    let mut invalid = good.as_bytes().to_vec();
    invalid[0] = 0xff;
    replace_trace(&path, &invalid);
    assert!(reader.read_new().is_err());
    assert!(reader.read_new().is_err());
    std::fs::write(&path, format!("{good}\n")).unwrap();
    let recovered = reader.read_new().unwrap();
    assert!(recovered.neu_begonnen);
    assert_eq!(recovered.events.len(), 1);
    assert!(!reader.read_new().unwrap().neu_begonnen);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missing_file_reports_a_pending_restart_once() {
    let dir = tmp("replace_missing");
    let path = dir.join("trace-1.jsonl");
    let mut reader = TraceReader::open(&path);
    assert!(!reader.read_new().unwrap().neu_begonnen);
    let good = format!("{}\n", zeile(1, "", "done", json!("ok")));
    std::fs::write(&path, good).unwrap();
    assert_eq!(reader.read_new().unwrap().events.len(), 1);

    std::fs::write(&path, [0xff, b'\n']).unwrap();
    assert!(reader.read_new().is_err());
    std::fs::remove_file(&path).unwrap();
    let missing = reader.read_new().unwrap();
    assert!(missing.neu_begonnen);
    assert!(missing.events.is_empty());
    assert!(!reader.read_new().unwrap().neu_begonnen);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A member's latest vote counts, as in `SwarmResult`: a withdrawal moves the
/// member from the approvals to the rejections, a reapproval moves it back.
#[test]
fn latest_vote_per_member_counts_in_the_swarm_view() {
    let dir = tmp("swarm_withdrawal");
    let pfad = dir.join("trace-1-1.jsonl");
    let vote = |seq: u64, von: &str, ja: bool| {
        zeile(
            seq,
            von,
            "structured",
            json!({"structured": {"kind": "swarm_event", "payload": {"vote_submitted": {"message": {
                "id": format!("v{seq}"), "swarm_id": "s1", "from": von, "to": "broadcast",
                "kind": "vote", "content": json!({"zustimmung": ja}).to_string(),
                "reply_to": null, "correlation_id": "msg-1", "created_at": 1, "hop_count": 0
            }}}}}),
        )
    };
    let vorschlag = zeile(
        1,
        "a",
        "structured",
        json!({"structured": {"kind": "swarm_event", "payload": {"proposal_created": {"message": {
            "id": "msg-1", "swarm_id": "s1", "from": "a", "to": "broadcast",
            "kind": "proposal", "content": "done", "reply_to": null,
            "correlation_id": null, "created_at": 1, "hop_count": 0
        }}}}}),
    );
    let ergebnis = zeile(
        6,
        "",
        "structured",
        json!({"structured": {"kind": "swarm_result", "payload": {
            "reason": "idle", "messages_sent": 0, "dead_letters": [], "turns": {},
            "proposals": [{"id": "msg-1", "from": "a", "approvals": ["c"], "accepted": false}],
            "required_approvals": 2
        }}}),
    );
    std::fs::write(
        &pfad,
        format!(
            "{vorschlag}\n{}\n{}\n{}\n{}\n{ergebnis}\n",
            vote(2, "b", true),
            vote(3, "b", false),
            vote(4, "c", false),
            vote(5, "c", true)
        ),
    )
    .unwrap();
    let mut reader = TraceReader::open(&pfad);
    let mut state = TraceState::new();
    state.extend(reader.read_new().unwrap().events);

    let s = state.swarm();
    assert_eq!(s.proposals.len(), 1);
    assert_eq!(s.proposals[0].approvals, vec!["c"], "b withdrew");
    assert_eq!(s.proposals[0].rejections, vec!["b"], "c approved again");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The status of the main agent after the events `data`.
fn status_after(name: &str, data: &[Value]) -> &'static str {
    let dir = tmp(name);
    let path = dir.join("t.jsonl");
    let lines: Vec<String> = data
        .iter()
        .zip(1..)
        .map(|(data, seq)| zeile(seq, "", "event", data.clone()))
        .collect();
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    let mut state = TraceState::new();
    state.extend(TraceReader::open(&path).read_new().unwrap().events);
    let _ = std::fs::remove_dir_all(&dir);
    state.agents()[0].status
}

#[test]
fn the_status_follows_the_run_and_not_the_last_event() {
    let step = json!({"step": {"step": 1}});
    let done = json!("done");
    let error = |name: Value| json!({"error": {"name": name, "error": "boom"}});
    let outcome = |outcome: &str| json!({"structured": {"kind": "run_outcome", "payload": {"outcome": outcome}}});
    let cancelled = json!({"cancelled": {"where_": "llm"}});
    let manifest = json!({"structured": {"kind": "run_manifest", "payload": {}}});
    for (events, status) in [
        // The agent goes on after the error of a tool.
        (vec![step.clone(), error(json!("read_file"))], "läuft"),
        // The second turn of a session.
        (
            vec![step.clone(), outcome("success"), done.clone(), step.clone()],
            "läuft",
        ),
        (
            vec![step.clone(), outcome("success"), done.clone()],
            "fertig",
        ),
        (
            vec![step.clone(), outcome("api_error"), done.clone()],
            "fehler",
        ),
        (
            vec![step.clone(), outcome("max_steps"), done.clone()],
            "fehler",
        ),
        (
            vec![step.clone(), outcome("cancelled"), done.clone()],
            "abgebrochen",
        ),
        // The steps of the second turn have another source.
        (
            vec![step.clone(), outcome("success"), done.clone(), manifest],
            "läuft",
        ),
        // Older traces have no outcome.
        (vec![step.clone(), done.clone()], "fertig"),
        (
            vec![step.clone(), error(Value::Null), done.clone()],
            "fehler",
        ),
        (vec![step.clone(), cancelled, done.clone()], "abgebrochen"),
    ] {
        assert_eq!(status_after("status", &events), status, "{events:?}");
    }
}

/// The jobs of `--each -j 2` share the trace and the empty source.
#[test]
fn an_agent_is_done_when_its_last_run_is() {
    let dir = tmp("parallel_runs");
    let path = dir.join("t.jsonl");
    let line = |seq: u64, run: u64, data: Value| {
        let mut line: Value = serde_json::from_str(&zeile(seq, "", "event", data)).unwrap();
        line["run_id"] = json!(run);
        format!("{line}\n")
    };
    let step = json!({"step": {"step": 1}});
    let mut lines = line(1, 1, step.clone()) + &line(2, 2, step) + &line(3, 1, json!("done"));
    let status = |lines: &str| {
        std::fs::write(&path, lines).unwrap();
        let mut state = TraceState::new();
        state.extend(TraceReader::open(&path).read_new().unwrap().events);
        state.agents()[0].status
    };
    assert_eq!(status(&lines), "läuft");
    lines += &line(4, 2, json!("done"));
    assert_eq!(status(&lines), "fertig");
    let _ = std::fs::remove_dir_all(&dir);
}
