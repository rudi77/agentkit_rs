//! Das Journal als Spezifikation: was ein Neustart wiederherstellt, was
//! toleriert wird und was ein harter Fehler bleibt.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use agentkit_work::store::REWRITE_MIN_BYTES;
use agentkit_work::{
    ProjectStatus, RunStatus, WorkBudget, WorkError, WorkEvent, WorkItem, WorkItemKind,
    WorkItemStatus, WorkProject, WorkRun, WorkStore, JOURNAL_FILE,
};

fn tmp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_work_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn project() -> WorkProject {
    WorkProject {
        id: "demo".into(),
        title: "Demo".into(),
        objective: "Testen".into(),
        workspace: ".".into(),
        status: ProjectStatus::Active,
        created_at_ms: 0,
        budget: WorkBudget::default(),
        git_isolation: false,
    }
}

fn run(id: &str) -> WorkRun {
    WorkRun {
        id: id.into(),
        project_id: "demo".into(),
        status: RunStatus::Running,
        started_at_ms: 0,
        completed_at_ms: None,
        base_revision: None,
        base_branch: None,
        completion_reason: None,
    }
}

fn item(id: &str, seq: u64) -> WorkItem {
    WorkItem {
        id: id.into(),
        run_id: "R-1".into(),
        title: format!("Item {id}"),
        description: String::new(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority: 5,
        seq,
        required_role: None,
        dependencies: vec![],
        acceptance_criteria: vec![],
        verification_policy: agentkit_work::VerificationPolicy::None,
        verifies: None,
        claims_promoted: false,
        executor: agentkit_work::ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: 3,
        updated_at_ms: 0,
    }
}

fn event_line(seq: u64, event: &WorkEvent) -> String {
    serde_json::to_string(&serde_json::json!({
        "schema_version": "1",
        "seq": seq,
        "at": 0,
        "event": event,
    }))
    .unwrap()
}

#[test]
fn replay_roundtrip_ueber_temp_ordner() {
    let dir = tmp_dir("replay");
    {
        let store = WorkStore::open(&dir).unwrap();
        store
            .submit(WorkEvent::ProjectCreated { project: project() })
            .unwrap();
        store
            .submit(WorkEvent::RunStarted { run: run("R-1") })
            .unwrap();
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item("W-1", 1),
            })
            .unwrap();
    }

    let reopened = WorkStore::open(&dir).unwrap();
    let snap = reopened.snapshot();
    assert_eq!(snap.seq, 3);
    assert_eq!(snap.runs["R-1"].status, RunStatus::Running);
    assert_eq!(snap.items["W-1"].status, WorkItemStatus::Pending);

    // IDs laufen nach dem Neustart weiter, statt vergebene zu überschreiben.
    assert_eq!(snap.next_item_id(), "W-2");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn unbekannte_schema_version_ist_ein_harter_fehler() {
    let dir = tmp_dir("unbekannte_version");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(JOURNAL_FILE),
        "{\"schema_version\":\"99\",\"seq\":1,\"at\":0,\"event\":{}}\n",
    )
    .unwrap();

    let err = WorkStore::open(&dir).unwrap_err();
    assert!(matches!(err, WorkError::Journal(_)), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn checkpoint_liefert_identischen_zustand_und_haengt_eine_snapshot_zeile_an() {
    // Regressionstest zu Befund 1 (Handprobe): ein früherer Entwurf rief hier
    // `Journal::rewrite` und ERSETZTE damit das gesamte Journal durch die eine
    // Snapshot-Zeile — dieser Test bestand damals auch, weil er nur prüfte,
    // dass die Zeilenzahl sinkt (`nachher_zeilen < vorher_zeilen` bzw. `== 1`).
    // Das widerspricht §14 des Konzepts (vollständige Auditierbarkeit,
    // Timeline, Replay) und machte `agentkit work events` nach dem ersten
    // Checkpoint praktisch wirkungslos. Der Fix HÄNGT die Snapshot-Zeile nur
    // noch an — das Journal WÄCHST bei einem Checkpoint um genau eine Zeile,
    // es schrumpft nicht.
    let dir = tmp_dir("checkpoint");
    let store = WorkStore::open(&dir).unwrap();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    for i in 1..=5u64 {
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item(&format!("W-{i}"), i),
            })
            .unwrap();
    }
    let vorher_zeilen = store.journal_lines().unwrap();

    store.checkpoint().unwrap();
    let nachher_zeilen = store.journal_lines().unwrap();
    assert_eq!(
        nachher_zeilen,
        vorher_zeilen + 1,
        "ein Checkpoint HÄNGT genau eine Snapshot-Zeile an, er kürzt nicht mehr"
    );

    let erwartet = store.snapshot();
    // Erzwungen durch Befund 1 (Sperrdatei): `store` bleibt sonst offen und
    // das folgende `open` scheitert an der eigenen Sperre.
    drop(store);
    let reopened = WorkStore::open(&dir).unwrap();
    let tatsaechlich = reopened.snapshot();
    assert_eq!(
        serde_json::to_value(&*erwartet).unwrap(),
        serde_json::to_value(&*tatsaechlich).unwrap(),
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn zwei_checkpoints_mit_ereignissen_dazwischen_verlieren_keine_historie() {
    // Der zentrale Regressionstest zu Befund 1: nach mehreren Checkpoints MIT
    // Ereignissen dazwischen müssen ALLE Ereignisse im Journal auffindbar
    // bleiben — nicht nur der letzte Snapshot. Vor der Korrektur hätte der
    // zweite `checkpoint()`-Aufruf (per `Journal::rewrite`) die beiden
    // `work_item_created`-Ereignisse für W-1/W-2 spurlos gelöscht.
    let dir = tmp_dir("zwei_checkpoints_historie");
    let store = WorkStore::open(&dir).unwrap();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    store.checkpoint().unwrap();

    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2),
        })
        .unwrap();
    store.checkpoint().unwrap();

    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-3", 3),
        })
        .unwrap();

    let content = std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    let event_kinds: Vec<String> = content
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| {
            v.get("event")
                .and_then(|e| e.get("kind"))
                .and_then(|k| k.as_str())
                .map(str::to_string)
        })
        .collect();
    let created_count = event_kinds
        .iter()
        .filter(|k| k.as_str() == "work_item_created")
        .count();
    assert_eq!(
        created_count, 3,
        "alle drei 'work_item_created'-Ereignisse (W-1, W-2, W-3) müssen erhalten bleiben: {event_kinds:?}"
    );
    assert!(
        event_kinds.contains(&"run_started".to_string()),
        "auch das früheste Ereignis vor dem ersten Checkpoint muss noch da sein: {event_kinds:?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn neu_geoeffneter_store_nach_mehreren_snapshots_spielt_nur_ereignisse_nach_dem_letzten_snapshot_ab(
) {
    // Regressionstest zu Befund 1, zweiter Teil: die Wiederaufnahme bleibt
    // O(1) zur Journallänge, obwohl jetzt mehrere Snapshot-Zeilen im Journal
    // stehen können (angehängt statt ersetzt). Miss das über
    // `WorkStore::events_replayed_on_open` (die dafür eingeführte
    // Beobachtungs-Naht, siehe `Journal::open`): nach dem letzten Checkpoint
    // liegt nur EIN weiteres Ereignis (W-4), also darf `open` auch nur
    // dieses eine über `apply` einspielen — nicht die zwölf davor.
    let dir = tmp_dir("replay_ab_letztem_snapshot");
    let store = WorkStore::open(&dir).unwrap();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1),
        })
        .unwrap();
    store.checkpoint().unwrap();

    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-3", 3),
        })
        .unwrap();
    store.checkpoint().unwrap();

    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-4", 4),
        })
        .unwrap();

    let erwartet = store.snapshot();
    drop(store);

    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(
        reopened.events_replayed_on_open(),
        1,
        "nur das eine Ereignis NACH dem letzten Snapshot (W-4) darf eingespielt werden"
    );
    assert_eq!(
        serde_json::to_value(&*erwartet).unwrap(),
        serde_json::to_value(&*reopened.snapshot()).unwrap(),
        "der Zustand nach dem Neuöffnen muss identisch zum Stand vor dem Neustart sein"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Store with one running item (W-1, attempt A-1), the starting point for
/// heartbeat lines: `LeaseRenewed` adds a line but no record.
fn store_with_running_item(dir: &std::path::Path) -> WorkStore {
    let store = WorkStore::open(dir).unwrap();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemClaimed {
            item: "W-1".into(),
            agent: "worker-1".into(),
            attempt: "A-1".into(),
            lease_expires_ms: 999_999_999,
            at_ms: 0,
        })
        .unwrap();
    store
}

fn heartbeat(store: &WorkStore) {
    store
        .submit(WorkEvent::LeaseRenewed {
            item: "W-1".into(),
            attempt: "A-1".into(),
            lease_expires_ms: 999_999_999,
            at_ms: 0,
        })
        .unwrap();
}

fn journal_bytes(dir: &std::path::Path) -> u64 {
    std::fs::metadata(dir.join(JOURNAL_FILE)).unwrap().len()
}

#[test]
fn above_the_compaction_threshold_open_shortens_the_journal_and_keeps_the_state() {
    // Compaction on OPEN (no longer on every checkpoint) must still happen
    // once the journal file passed `REWRITE_MIN_BYTES` and is mostly
    // superseded history (`REWRITE_FACTOR`, see `store/mod.rs`). Heartbeat
    // lines (`LeaseRenewed`) on one item add bytes but no record: their
    // whole volume is history a rewrite can drop.
    let dir = tmp_dir("compaction_on_open");
    let store = store_with_running_item(&dir);
    while journal_bytes(&dir) < REWRITE_MIN_BYTES {
        heartbeat(&store);
    }

    let lines_before = store.journal_lines().unwrap();
    let expected = store.snapshot();
    drop(store);

    let reopened = WorkStore::open(&dir).unwrap();
    let lines_after = reopened.journal_lines().unwrap();
    assert!(
        lines_after < lines_before,
        "open() must compact above the threshold: {lines_after} < {lines_before}"
    );
    assert_eq!(
        serde_json::to_value(&*expected).unwrap(),
        serde_json::to_value(&*reopened.snapshot()).unwrap(),
        "compaction must not change the state"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn heartbeats_below_the_byte_threshold_do_not_make_open_rewrite() {
    // #82: the old line rule (more than 256 lines and more than two lines
    // per record) rewrote far too early: these 300 heartbeats of one attempt
    // already crossed it and the open dropped the history.
    let dir = tmp_dir("heartbeats_below_threshold");
    let store = store_with_running_item(&dir);
    for _ in 0..300 {
        heartbeat(&store);
    }
    let lines_before = store.journal_lines().unwrap();
    assert!(journal_bytes(&dir) < REWRITE_MIN_BYTES);
    drop(store);

    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(
        reopened.journal_lines().unwrap(),
        lines_before,
        "below the byte threshold open() must keep every line"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn abgeschnittene_letzte_zeile_wird_toleriert_und_der_rest_bleibt_intakt() {
    let dir = tmp_dir("truncated");
    {
        let store = WorkStore::open(&dir).unwrap();
        store
            .submit(WorkEvent::ProjectCreated { project: project() })
            .unwrap();
        store
            .submit(WorkEvent::RunStarted { run: run("R-1") })
            .unwrap();
    }

    // Absturz mitten im Schreiben simulieren: eine unvollständige JSON-Zeile
    // ohne abschließende Klammer/Zeilenumbruch anhängen.
    let mut content = std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    content
        .push_str("{\"schema_version\":\"1\",\"seq\":3,\"at\":0,\"event\":{\"kind\":\"work_item_c");
    std::fs::write(dir.join(JOURNAL_FILE), &content).unwrap();

    let store = WorkStore::open(&dir).unwrap();
    let snap = store.snapshot();
    assert_eq!(snap.seq, 2, "nur die zwei vollständigen Ereignisse zählen");
    assert_eq!(snap.runs["R-1"].status, RunStatus::Running);

    // Nächstes Schreiben überschreibt die abgeschnittene Zeile.
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1),
        })
        .unwrap();
    // Erzwungen durch Befund 1 (Sperrdatei): `store` bleibt sonst offen und
    // das folgende `open` scheitert an der eigenen Sperre.
    drop(store);
    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(reopened.snapshot().items.len(), 1);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kaputte_zeile_in_der_mitte_ist_ein_harter_fehler() {
    let dir = tmp_dir("broken_middle");
    std::fs::create_dir_all(&dir).unwrap();
    let line1 = event_line(1, &WorkEvent::ProjectCreated { project: project() });
    let line3 = event_line(2, &WorkEvent::RunStarted { run: run("R-1") });
    let content = format!("{line1}\nnicht einmal JSON\n{line3}\n");
    std::fs::write(dir.join(JOURNAL_FILE), content).unwrap();

    let err = WorkStore::open(&dir).unwrap_err();
    assert!(matches!(err, WorkError::Journal(_)), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn zehn_leser_und_ein_schreiber_arbeiten_gleichzeitig() {
    let store = Arc::new(WorkStore::in_memory());
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();

    let readers = 10;
    let leseschleifen = 200;
    let writes = 50u64;
    let barrier = Arc::new(Barrier::new(readers + 1));
    let gelesen = Arc::new(AtomicUsize::new(0));

    thread::scope(|scope| {
        for _ in 0..readers {
            let store = store.clone();
            let barrier = barrier.clone();
            let gelesen = gelesen.clone();
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..leseschleifen {
                    let snap = store.snapshot();
                    // Die eigentliche Frage dieses Tests: ist ein Snapshot IN SICH
                    // stimmig, während nebenher geschrieben wird? `seq` zählt alle
                    // Ereignisse, `items` nur die WorkItemCreated — vor der Schleife
                    // sind genau zwei andere Ereignisse gelaufen. Ein zerrissener
                    // Snapshot (Items einer neueren Fassung, seq einer älteren oder
                    // umgekehrt) verletzt diese Gleichung sofort.
                    assert_eq!(
                        snap.seq,
                        2 + snap.items.len() as u64,
                        "zerrissener Snapshot: seq={} items={}",
                        snap.seq,
                        snap.items.len()
                    );
                    gelesen.fetch_add(1, Ordering::Relaxed);
                }
            });
        }

        let store_w = store.clone();
        scope.spawn(move || {
            barrier.wait();
            for i in 1..=writes {
                store_w
                    .submit(WorkEvent::WorkItemCreated {
                        item: item(&format!("W-{i}"), i),
                    })
                    .unwrap();
            }
        });
    });

    // Keine verlorene Mutation: genau `writes` Items, seq lückenlos.
    assert_eq!(store.snapshot().items.len(), writes as usize);
    assert_eq!(store.snapshot().seq, 2 + writes);
    // Jeder Leser ist vollständig durchgelaufen — keiner hing, keiner brach ab.
    //
    // Vorher stand hier `gelesen > 0` auf der SUMME der gesehenen Items. Das
    // prüfte nicht den Store, sondern das Scheduling: kommt der Schreiber-Thread
    // erst dran, nachdem alle 2000 Leseoperationen durch sind, ist die Summe
    // null und der Test fällt, obwohl nichts kaputt ist. Genau so ist er im
    // Release-Lauf zu v0.22.0 auf ubuntu-latest gescheitert. Die Verschränkung
    // lässt sich nicht erzwingen — die Stimmigkeit jedes einzelnen Snapshots
    // schon, und die prüft die Schleife oben jetzt bei jedem Durchlauf.
    assert_eq!(gelesen.load(Ordering::Relaxed), readers * leseschleifen);
}

#[test]
fn ein_snapshot_aendert_sich_nicht_unter_dem_leser() {
    let store = WorkStore::in_memory();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1),
        })
        .unwrap();

    let vorher = store.snapshot();
    let anzahl_vorher = vorher.items.len();

    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2),
        })
        .unwrap();

    // Der bereits gehaltene Snapshot bleibt exakt, was er war …
    assert_eq!(vorher.items.len(), anzahl_vorher);
    // … der nächste sieht die Mutation.
    assert_eq!(store.snapshot().items.len(), anzahl_vorher + 1);
}

#[test]
fn replay_von_snapshot_zeile_plus_folgeereignissen_lehnt_keine_duplikate_ab() {
    // Absicherung gegen einen Regress durch die Duplikat-Ablehnung in
    // `state::apply` (§2 im Review): eine Snapshot-Zeile enthält ihre
    // Datensätze bereits — `Journal::open` überspringt beim Replay ALLES vor
    // der letzten Snapshot-Zeile, statt es zusätzlich über `apply`
    // einzuspielen (siehe dort). Das Journal enthält seit der Korrektur von
    // Befund 1 (Checkpoint hängt an, statt zu ersetzen) das ursprüngliche
    // `work_item_created` für W-1 weiterhin PHYSISCH VOR der Snapshot-Zeile —
    // würde das Replay diese alte Zeile versehentlich zusätzlich anwenden,
    // liefe das direkt in die Duplikat-Ablehnung (W-1 existiert laut
    // Snapshot ja schon).
    let dir = tmp_dir("replay_snapshot_plus_events");
    let store = WorkStore::open(&dir).unwrap();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1),
        })
        .unwrap();

    // Hängt eine Snapshot-Zeile mit W-1 darin an (3 Ereignis-Zeilen + 1
    // Snapshot-Zeile = 4 — die früheren Ereignis-Zeilen bleiben erhalten).
    store.checkpoint().unwrap();
    assert_eq!(store.journal_lines().unwrap(), 4);

    // Danach zwei neue Ereignis-Zeilen HINTER der Snapshot-Zeile.
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-3", 3),
        })
        .unwrap();
    drop(store);

    // Neustart: muss Snapshot-Zeile (W-1) plus die zwei Folge-Ereignisse
    // (W-2, W-3) anstandslos wiederherstellen — kein Duplikat, keine Ablehnung.
    let reopened = WorkStore::open(&dir).unwrap();
    let snap = reopened.snapshot();
    assert_eq!(snap.items.len(), 3);
    assert!(snap.items.contains_key("W-1"));
    assert!(snap.items.contains_key("W-2"));
    assert!(snap.items.contains_key("W-3"));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn checkpoint_und_neustart_bleiben_moeglich_obwohl_apply_ein_zweites_project_created_ablehnt() {
    // Snapshot-Zeilen werden beim Öffnen DIREKT als Zustand eingesetzt, nicht
    // über `apply` appliziert (siehe `Journal::open`) — die neue Ablehnung
    // eines zweiten `ProjectCreated` in `state::apply` darf einen ganz
    // normalen Checkpoint+Neustart-Zyklus deshalb nicht verhindern, obwohl
    // das Projekt selbst Teil jeder Snapshot-Zeile ist.
    let dir = tmp_dir("checkpoint_project_created_unaffected");
    let store = WorkStore::open(&dir).unwrap();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    store.checkpoint().unwrap();
    drop(store);

    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(reopened.snapshot().project.as_ref().unwrap().id, "demo");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn budget_updated_ueberlebt_einen_neustart() {
    let dir = tmp_dir("budget_updated_restart");
    {
        let store = WorkStore::open(&dir).unwrap();
        store
            .submit(WorkEvent::ProjectCreated { project: project() })
            .unwrap();
        let budget = WorkBudget {
            max_steps_per_attempt: 80,
            ..WorkBudget::default()
        };
        store
            .submit(WorkEvent::BudgetUpdated { budget, at_ms: 0 })
            .unwrap();
    }

    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(
        reopened
            .snapshot()
            .project
            .as_ref()
            .unwrap()
            .budget
            .max_steps_per_attempt,
        80
    );

    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------- Befund 1: Sperrdatei

/// Befund 1 des Code-Reviews (schwerster Befund): `WorkStore` sperrte bisher
/// nur PROZESSINTERN (`RwLock`/`Mutex`) — nichts verhinderte ein zweites
/// `WorkStore::open` auf demselben Verzeichnis, weder im selben Prozess noch
/// über Prozessgrenzen hinweg. Zwei unabhängige Schreiber hätten IDs aus
/// ihrem je eigenen Snapshot berechnet und dieselbe ID doppelt ans Journal
/// angehängt — der nächste `WorkStore::open` wäre beim Replay in die
/// (korrekte) Duplikat-Ablehnung in `state::apply` gelaufen und DAUERHAFT
/// gescheitert, weil jeder weitere Öffnungsversuch dasselbe kaputte Journal
/// erneut liest. Die Sperrdatei (`work.lock`, `create_new`) verhindert das
/// strukturell: ein zweiter `open` auf demselben Verzeichnis scheitert
/// sichtbar, solange der erste Store lebt — und gelingt wieder, sobald er
/// fällt (Neustart-Tests im Rest dieser Datei verlassen sich genau darauf).
#[test]
fn zweiter_open_scheitert_solange_der_erste_lebt_und_gelingt_nach_dem_fallenlassen_wieder() {
    let dir = tmp_dir("lock_exclusive");
    let erster = WorkStore::open(&dir).unwrap();

    let zweiter = WorkStore::open(&dir);
    assert!(
        matches!(zweiter, Err(WorkError::Locked(_))),
        "zweiter Open-Versuch hätte an der Sperre scheitern müssen: {zweiter:?}"
    );

    drop(erster);
    let dritter = WorkStore::open(&dir);
    assert!(
        dritter.is_ok(),
        "nach dem Fallenlassen des ersten Stores muss 'open' wieder gelingen: {dritter:?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Die Fehlermeldung muss den Pfad und (soweit lesbar) die PID des Halters
/// nennen — sonst weiß der Bediener nicht, WELCHER Prozess gemeint ist oder
/// welche Datei er im Ernstfall manuell entfernen müsste.
#[test]
fn sperrfehler_nennt_pfad_und_pid_des_halters() {
    let dir = tmp_dir("lock_message");
    let erster = WorkStore::open(&dir).unwrap();

    let err = WorkStore::open(&dir).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("work.lock"), "{msg}");
    assert!(
        msg.contains(&std::process::id().to_string()),
        "eigene PID (einziger Prozess im Test) sollte in der Meldung stehen: {msg}"
    );

    drop(erster);
    std::fs::remove_dir_all(&dir).ok();
}

/// `WorkStore::force_unlock` entfernt eine zurückgebliebene Sperrdatei ohne
/// Prüfung — der Ausweg für `--force`, wenn ein abgestürzter Prozess sie
/// hinterlassen hat. Simuliert das, indem die Sperrdatei eines gefallenen
/// Stores (Absturz-Ersatz: der Store wird NICHT sauber gedroppt, sondern
/// `std::mem::forget`-t, damit die Sperrdatei wie nach einem `SIGKILL`
/// zurückbleibt) manuell übernommen wird.
#[test]
fn force_unlock_entfernt_eine_zurueckgebliebene_sperre_und_open_gelingt_danach() {
    let dir = tmp_dir("force_unlock");
    let store = WorkStore::open(&dir).unwrap();
    // Absturz-Ersatz: `Drop` läuft absichtlich NICHT, die Sperrdatei bleibt
    // liegen wie nach einem `SIGKILL`.
    std::mem::forget(store);

    assert!(matches!(WorkStore::open(&dir), Err(WorkError::Locked(_))));

    WorkStore::force_unlock(&dir).unwrap();
    let reopened = WorkStore::open(&dir);
    assert!(reopened.is_ok(), "{reopened:?}");

    std::fs::remove_dir_all(&dir).ok();
}

const CHILD_DIR: &str = "AGENTKIT_WORK_TEST_CHILD_DIR";

/// Not a test of its own but the body of the child process below: it holds a
/// store open until it is killed.
#[test]
fn child_holds_a_store() {
    if let Ok(dir) = std::env::var(CHILD_DIR) {
        let _store = WorkStore::open(&dir).unwrap();
        std::fs::write(std::path::Path::new(&dir).join("ready"), "").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

/// A living process keeps everybody else out; a killed one leaves its
/// `work.lock` behind, and the next run opens the project without `--force`.
#[test]
fn a_killed_process_does_not_lock_the_project() {
    let dir = tmp_dir("lock_killed");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["child_holds_a_store", "--exact", "--test-threads=1"])
        .env(CHILD_DIR, &dir)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let begin = std::time::Instant::now();
    while !dir.join("ready").exists() && begin.elapsed().as_secs() < 30 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let while_alive = WorkStore::open(&dir);
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(
        matches!(while_alive, Err(WorkError::Locked(_))),
        "{while_alive:?}"
    );
    assert!(dir.join("work.lock").exists());
    let store = WorkStore::open(&dir).unwrap();
    drop(store);
    assert!(!dir.join("work.lock").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// A run of an older version holds only the existence of the file, so a bare
/// PID keeps blocking.
#[test]
fn a_lock_file_of_an_older_version_still_blocks() {
    let dir = tmp_dir("lock_legacy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("work.lock"), "1").unwrap();
    assert!(matches!(WorkStore::open(&dir), Err(WorkError::Locked(_))));
    assert!(dir.join("work.lock").exists());
    WorkStore::force_unlock(&dir).unwrap();
    assert!(WorkStore::open(&dir).is_ok());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn store_ist_ueber_threads_teilbar() {
    // Der Typ MUSS Send+Sync sein — sonst kann ihn kein Worker-Thread halten.
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Arc<WorkStore>>();
}

/// Vorwärtskompatibilität (Phase 5a, Vorgabe 2): ein Journal aus der Zeit vor
/// `VerificationPolicy` hat kein `verification_policy`-Feld am Item —
/// `#[serde(default)]` muss es trotzdem laden, mit `VerificationPolicy::None`.
/// Das Item wird hier bewusst als Rohtext geschrieben (nicht über `item()`,
/// das schon das neue Feld setzt), um genau das ALTE Journal-Format nachzubilden.
#[test]
fn journal_ohne_verification_policy_feld_laedt_weiter() {
    let dir = tmp_dir("ohne_verification_feld");
    std::fs::create_dir_all(&dir).unwrap();
    let project_line = serde_json::json!({
        "schema_version": "1",
        "seq": 1,
        "at": 0,
        "event": {"kind": "project_created", "project": project()},
    });
    let run_line = serde_json::json!({
        "schema_version": "1",
        "seq": 2,
        "at": 0,
        "event": {"kind": "run_started", "run": run("R-1")},
    });
    let item_line = serde_json::json!({
        "schema_version": "1",
        "seq": 3,
        "at": 0,
        "event": {
            "kind": "work_item_created",
            "item": {
                "id": "W-1",
                "run_id": "R-1",
                "title": "Altes Item",
                "description": "Ohne verification_policy im Journal.",
                "kind": "implementation",
                "status": "pending",
                "priority": 5,
                "seq": 1,
                "required_role": null,
                "dependencies": [],
                "acceptance_criteria": [],
                "attempt_count": 0,
                "max_attempts": 3,
                "updated_at_ms": 0
            }
        },
    });
    let content = format!("{project_line}\n{run_line}\n{item_line}\n");
    std::fs::write(dir.join(JOURNAL_FILE), content).unwrap();

    let store = WorkStore::open(&dir).unwrap();
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.items["W-1"].verification_policy,
        agentkit_work::VerificationPolicy::None
    );

    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------- Befund 1: Ausgangsbranch

/// Vorwärtskompatibilität für die Korrektur aus Befund 1 der Handprobe: ein
/// Journal von VOR dieser Korrektur hat kein `base_branch`-Feld am Lauf —
/// `#[serde(default)]` muss es trotzdem laden, mit `base_branch == None`
/// (exakt das Verhalten vor der Korrektur: `cmd_run` lässt den Git-Zustand
/// dann unangetastet). Der Lauf wird hier bewusst als Rohtext geschrieben
/// (nicht über `run()`, das schon das neue Feld setzt), um genau das ALTE
/// Journal-Format nachzubilden.
#[test]
fn journal_ohne_base_branch_feld_laedt_weiter() {
    let dir = tmp_dir("ohne_base_branch_feld");
    std::fs::create_dir_all(&dir).unwrap();
    let project_line = serde_json::json!({
        "schema_version": "1",
        "seq": 1,
        "at": 0,
        "event": {"kind": "project_created", "project": project()},
    });
    let run_line = serde_json::json!({
        "schema_version": "1",
        "seq": 2,
        "at": 0,
        "event": {
            "kind": "run_started",
            "run": {
                "id": "R-1",
                "project_id": "demo",
                "status": "running",
                "started_at_ms": 0,
                "completed_at_ms": null,
                "base_revision": null,
                "completion_reason": null
            }
        },
    });
    let content = format!("{project_line}\n{run_line}\n");
    std::fs::write(dir.join(JOURNAL_FILE), content).unwrap();

    let store = WorkStore::open(&dir).unwrap();
    let snapshot = store.snapshot();
    assert_eq!(snapshot.runs["R-1"].base_branch, None);

    std::fs::remove_dir_all(&dir).ok();
}

/// Der Ausgangsbranch überlebt einen Neustart des Stores — er steht im
/// Journal (`RunStarted::run.base_branch`), nicht nur im Speicher. Ohne diese
/// Eigenschaft könnte `cmd_run` nach einem Prozessneustart nicht mehr
/// rekonstruieren, wohin ein stehen gebliebener Item-Branch zurückgehört
/// (Befund 1 der Handprobe).
#[test]
fn base_branch_uebersteht_einen_neustart_des_stores() {
    let dir = tmp_dir("base_branch_neustart");
    std::fs::create_dir_all(&dir).unwrap();
    {
        let store = WorkStore::open(&dir).unwrap();
        store
            .submit(WorkEvent::ProjectCreated { project: project() })
            .unwrap();
        let mut r = run("R-1");
        r.base_branch = Some("main".to_string());
        store.submit(WorkEvent::RunStarted { run: r }).unwrap();
    }

    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(
        reopened.snapshot().runs["R-1"].base_branch,
        Some("main".to_string())
    );

    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------ Befund 0: sperrfreier Lesepfad

/// `WorkStore::open_read_only` darf NIE `work.lock` anlegen — sonst wäre es
/// keine sperrfreie Lesart, sondern nur ein zweiter Name für dieselbe Sperre.
/// Der Beweis: ein normaler, schreibender `WorkStore::open` gelingt sowohl
/// VOR als auch NACH einem `open_read_only`-Aufruf auf demselben Verzeichnis.
#[test]
fn open_read_only_legt_keine_sperrdatei_an() {
    let dir = tmp_dir("read_only_no_lock");
    {
        let store = WorkStore::open(&dir).unwrap();
        store
            .submit(WorkEvent::ProjectCreated { project: project() })
            .unwrap();
    }

    let state = WorkStore::open_read_only(&dir).unwrap();
    assert!(state.project.is_some());
    assert!(
        !dir.join("work.lock").exists(),
        "open_read_only darf keine Sperrdatei hinterlassen"
    );

    // Ein normaler, schreibender Open gelingt direkt danach — keine Sperre
    // im Weg, die ein sperrfreier Leser hinterlassen hätte.
    let writer = WorkStore::open(&dir).unwrap();
    drop(writer);

    std::fs::remove_dir_all(&dir).ok();
}

/// Über den sperrfrei geöffneten Zustand lässt sich strukturell nicht
/// schreiben: `WorkStore::open_read_only` liefert einen [`agentkit_work::WorkState`]-
/// WERT zurück, keinen `WorkStore` — es gibt schlicht keine `submit`/
/// `submit_with`/`checkpoint`-Methode, die man aufrufen könnte. Dieser Test
/// belegt die Kehrseite davon: ein sperrfrei gelesener Zustand ändert NICHTS
/// am Journal — ein direkt anschließendes `WorkStore::open` (der schreibende
/// Pfad) sieht exakt denselben Zustand, nicht etwa eine durch das Lesen
/// veränderte Journal-Datei.
#[test]
fn ueber_einen_sperrfrei_gelesenen_zustand_laesst_sich_nicht_schreiben() {
    let dir = tmp_dir("read_only_immutable");
    {
        let store = WorkStore::open(&dir).unwrap();
        store
            .submit(WorkEvent::ProjectCreated { project: project() })
            .unwrap();
        store
            .submit(WorkEvent::RunStarted { run: run("R-1") })
            .unwrap();
    }
    let before = std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();

    let read_only_state = WorkStore::open_read_only(&dir).unwrap();
    assert_eq!(read_only_state.runs["R-1"].status, RunStatus::Running);

    let after = std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    assert_eq!(
        before, after,
        "ein sperrfreier Lesevorgang darf das Journal nicht verändern"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Der Kern von Befund 0: `status`/`items`/`events`/`list` (bzw. hier direkt
/// `WorkStore::open_read_only`) müssen funktionieren, während ein anderer
/// Store dasselbe Verzeichnis SCHREIBEND offen hält — genau der Fall, den
/// `agentkit work run` erzeugt.
#[test]
fn open_read_only_gelingt_waehrend_ein_anderer_store_schreibend_offen_ist() {
    let dir = tmp_dir("read_only_during_write_lock");
    let writer = WorkStore::open(&dir).unwrap();
    writer
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();

    // Der schreibende Pfad scheitert weiterhin an der Sperre.
    assert!(matches!(WorkStore::open(&dir), Err(WorkError::Locked(_))));

    // Der sperrfreie Lesepfad scheitert NICHT.
    let state = WorkStore::open_read_only(&dir).unwrap();
    assert!(state.project.is_some());

    drop(writer);
    std::fs::remove_dir_all(&dir).ok();
}

/// Eine unvollständige LETZTE Journal-Zeile (Absturz — oder ein GERADE
/// laufendes `append` eines Schreibers) wird über den sperrfreien Lesepfad
/// GENAUSO toleriert wie über den schreibenden (`abgeschnittene_letzte_zeile_
/// wird_toleriert_und_der_rest_bleibt_intakt` oben): der Zustand bis zur
/// letzten VOLLSTÄNDIGEN Zeile kommt zurück, kein Fehler. Anders als beim
/// schreibenden Pfad darf die Datei dabei aber NICHT verändert werden — ein
/// Leser darf einem eventuell noch lebenden Schreiber nicht die Datei unter
/// der Feder wegziehen (Befund 0, zweiter Teil).
///
/// Bewusst mit einem noch OFFENEN Schreib-Store (`writer` bleibt bis zum
/// Ende in Scope, `work.lock` ist die ganze Zeit gehalten): genau das ist
/// die Lage, die Befund 0 beschreibt — ein Snapshot, der WÄHREND eines
/// laufenden Schreibvorgangs gelesen wird, kann eine halb geschriebene
/// letzte Zeile sehen. Der sperrfreie Lesepfad darf trotzdem nicht scheitern
/// und darf die Datei des lebenden Schreibers nicht anfassen.
#[test]
fn sperrfreies_lesen_bei_unvollstaendiger_letzter_zeile_liefert_stand_bis_zur_letzten_vollstaendigen_zeile(
) {
    let dir = tmp_dir("read_only_truncated");
    let writer = WorkStore::open(&dir).unwrap();
    writer
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    writer
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();

    // Absturz mitten im Schreiben simulieren — bzw. ein GERADE laufendes
    // `append` eines anderen Prozesses: eine unvollständige JSON-Zeile ohne
    // abschließende Klammer/Zeilenumbruch. `writer` bleibt dabei OFFEN
    // (hält `work.lock` weiter) — der sperrfreie Lesepfad darf das nicht
    // stören.
    let mut content = std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    content
        .push_str("{\"schema_version\":\"1\",\"seq\":3,\"at\":0,\"event\":{\"kind\":\"work_item_c");
    std::fs::write(dir.join(JOURNAL_FILE), &content).unwrap();

    let state = WorkStore::open_read_only(&dir).unwrap();
    assert_eq!(state.seq, 2, "nur die zwei vollständigen Ereignisse zählen");
    assert_eq!(state.runs["R-1"].status, RunStatus::Running);

    // Anders als beim schreibenden Pfad (siehe oben) bleibt die Datei
    // UNVERÄNDERT — inklusive der kaputten Bytes. Ein Leser repariert nichts.
    let after = std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    assert_eq!(
        after, content,
        "ein sperrfreier Lesevorgang darf die abgeschnittene Zeile nicht von der Platte entfernen"
    );

    drop(writer);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_large_state_with_little_history_is_not_rewritten() {
    // `REWRITE_FACTOR`: the file is above `REWRITE_MIN_BYTES`, but almost all
    // of it is live state (one item with a large description), so a rewrite
    // would not even halve it and must not happen.
    let dir = tmp_dir("large_state_little_history");
    let store = WorkStore::open(&dir).unwrap();
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    let mut big = item("W-1", 1);
    big.description = "x".repeat(REWRITE_MIN_BYTES as usize);
    store
        .submit(WorkEvent::WorkItemCreated { item: big })
        .unwrap();
    let lines_before = store.journal_lines().unwrap();
    assert!(journal_bytes(&dir) >= REWRITE_MIN_BYTES);
    drop(store);

    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(
        reopened.journal_lines().unwrap(),
        lines_before,
        "below REWRITE_FACTOR x snapshot size open() must keep every line"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_compacted_journal_reopens_to_the_same_state() {
    // The rewrite must leave a journal that replays on its own: open twice,
    // the second open reads only the snapshot line the first one wrote.
    let dir = tmp_dir("compacted_reopens");
    let store = store_with_running_item(&dir);
    while journal_bytes(&dir) < REWRITE_MIN_BYTES {
        heartbeat(&store);
    }
    let expected = serde_json::to_value(&*store.snapshot()).unwrap();
    drop(store);

    let compacted = WorkStore::open(&dir).unwrap();
    assert_eq!(compacted.journal_lines().unwrap(), 1, "open() must compact");
    drop(compacted);

    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(reopened.journal_lines().unwrap(), 1);
    assert_eq!(
        serde_json::to_value(&*reopened.snapshot()).unwrap(),
        expected,
        "the compacted journal must replay to the state before compaction"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Random valid and invalid events, checkpoints, restarts and readers that
/// hold a snapshot for a while. The store reuses replaced states, so a
/// rejected event or a held snapshot must never leak into a later state.
#[test]
fn random_events_replay_to_the_live_state_and_never_change_a_held_snapshot() {
    use agentkit_work::AttemptStatus;

    for seed in 1..=20u64 {
        let dir = tmp_dir(&format!("random_events_{seed}"));
        let mut store = store_with_running_item(&dir);
        let mut held = Vec::new();
        let mut rejected = 0;
        let mut random = seed;
        for at_ms in 1..=300u64 {
            // Linear congruential generator: reproducible without a dependency.
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let pick = |shift: u32, n: u64| (random >> shift) % n;
            let state = store.snapshot();
            let item_id = format!("W-{}", 1 + pick(40, state.items.len() as u64 + 1));
            let attempt = format!("A-{}", 1 + pick(48, state.attempts.len() as u64 + 1));
            let event = match pick(33, 9) {
                0 => WorkEvent::WorkItemCreated {
                    item: item(&item_id, at_ms),
                },
                1 | 2 => WorkEvent::WorkItemClaimed {
                    item: item_id,
                    agent: "worker-1".into(),
                    attempt: state.next_attempt_id(),
                    lease_expires_ms: at_ms,
                    at_ms,
                },
                // A wrong attempt fails after `apply` has touched the item.
                3 | 4 => WorkEvent::LeaseRenewed {
                    item: item_id,
                    attempt,
                    lease_expires_ms: at_ms,
                    at_ms,
                },
                5 => WorkEvent::AttemptFinished {
                    attempt,
                    status: AttemptStatus::Failed,
                    summary: None,
                    failure: None,
                    steps: 1,
                    tool_calls: 1,
                    at_ms,
                },
                6 => WorkEvent::WorkItemFailed {
                    item: item_id,
                    attempt,
                    at_ms,
                },
                7 => WorkEvent::WorkItemReleased {
                    item: item_id,
                    reason: "test".into(),
                    at_ms,
                },
                _ => WorkEvent::WorkItemDeleted {
                    item: item_id,
                    at_ms,
                },
            };
            let before = (*state).clone();
            // Often a reader keeps the snapshot across the next commits.
            if pick(20, 3) == 0 {
                held.push((state, before.clone()));
            } else {
                drop(state);
            }
            // Checkpoints journal the live state, so replay alone could repeat
            // a wrong one. Compare with the same event on an unshared copy.
            let mut expected = before.clone();
            if store.submit(event.clone()).is_ok() {
                expected.apply(&event).unwrap();
                expected.seq += 1;
            } else {
                rejected += 1;
                expected = before;
            }
            assert_eq!(*store.snapshot(), expected, "seed {seed}, step {at_ms}");
            if pick(24, 20) == 0 {
                store.checkpoint().unwrap();
            }
            if pick(28, 5) == 0 {
                held.clear();
            }
            for (snapshot, copy) in &held {
                assert_eq!(**snapshot, *copy, "seed {seed}, step {at_ms}");
            }
            if at_ms % 100 == 0 {
                let live = store.snapshot();
                assert_eq!(WorkStore::open_read_only(&dir).unwrap(), *live);
                drop(store);
                store = WorkStore::open(&dir).unwrap();
                assert_eq!(store.snapshot(), live);
            }
        }
        assert!((1..300).contains(&rejected), "both outcomes: {rejected}");
        drop(store);
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
#[ignore = "manual release benchmark, see README"]
fn work_state_clone_and_event_append() {
    use std::hint::black_box;
    use std::time::{Duration, Instant};

    const WARMUP: u64 = 50;
    const SAMPLES: u64 = 501;

    fn percentiles(times: &mut [Duration]) -> (f64, f64) {
        times.sort_unstable();
        let micros = |i: usize| times[i].as_secs_f64() * 1e6;
        (micros(times.len() / 2), micros(times.len() * 95 / 100))
    }

    println!("items | clone p50 / p95 (us) | submit p50 / p95 (us) | clone / submit (p50)");
    for size in [10, 100, 1_000] {
        let dir = tmp_dir("clone_and_append");
        let store = store_with_running_item(&dir);
        for i in 2..=size {
            store
                .submit(WorkEvent::WorkItemCreated {
                    item: item(&format!("W-{i}"), i),
                })
                .unwrap();
        }
        let lines = store.journal_lines().unwrap();
        // Run submits first so a standalone clone and drop cannot prime
        // the cache or allocator immediately before each measured submit.
        let mut submits = Vec::with_capacity(SAMPLES as usize);
        for at_ms in 1..=WARMUP + SAMPLES {
            // A heartbeat changes the state without growing any map.
            let event = WorkEvent::LeaseRenewed {
                item: "W-1".into(),
                attempt: "A-1".into(),
                lease_expires_ms: 999_999_999 + at_ms,
                at_ms,
            };
            let start = Instant::now();
            store.submit(event).unwrap();
            let submit_time = start.elapsed();
            if at_ms > WARMUP {
                submits.push(submit_time);
            }
        }
        let current = store.snapshot();
        assert_eq!(current.items.len() as u64, size);
        assert_eq!(store.journal_lines(), Some(lines + WARMUP + SAMPLES));

        let mut clones = Vec::with_capacity(SAMPLES as usize);
        for sample in 1..=WARMUP + SAMPLES {
            let start = Instant::now();
            let copy = black_box((*current).clone());
            let clone_time = start.elapsed();
            drop(copy);
            if sample > WARMUP {
                clones.push(clone_time);
            }
        }
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();

        let (clone, clone_p95) = percentiles(&mut clones);
        let (submit, submit_p95) = percentiles(&mut submits);
        println!(
            "{size:>5} | {clone:>8.2} / {clone_p95:>7.2} | {submit:>9.2} / {submit_p95:>7.2} | {:>5.1}%",
            100.0 * clone / submit
        );
    }
}

/// A journal with two events, followed by `tail`.
fn journal_with_tail(name: &str, tail: &[u8]) -> std::path::PathBuf {
    let dir = tmp_dir(name);
    std::fs::create_dir_all(&dir).unwrap();
    let project = event_line(1, &WorkEvent::ProjectCreated { project: project() });
    let started = event_line(2, &WorkEvent::RunStarted { run: run("R-1") });
    let mut content = format!("{project}\n{started}\n").into_bytes();
    content.extend_from_slice(tail);
    std::fs::write(dir.join(JOURNAL_FILE), content).unwrap();
    dir
}

/// An event line that stops after the first of the two bytes of `ü`.
fn cut_inside_a_character() -> Vec<u8> {
    let mut line = "{\"schema_version\":\"1\",\"seq\":3,\"at\":0,\"event\":{\"kind\":\"Grü"
        .as_bytes()
        .to_vec();
    line.pop();
    line
}

#[test]
fn a_last_line_cut_inside_a_multibyte_character_is_dropped() {
    let dir = journal_with_tail("cut_character", &cut_inside_a_character());

    assert_eq!(WorkStore::open_read_only(&dir).unwrap().seq, 2);
    let store = WorkStore::open(&dir).unwrap();
    assert_eq!(store.snapshot().seq, 2);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1),
        })
        .unwrap();
    drop(store);
    // The next event took the place of the incomplete line.
    let reopened = WorkStore::open(&dir).unwrap();
    assert_eq!(reopened.snapshot().items.len(), 1);
    drop(reopened);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_complete_line_that_is_not_utf8_stays_an_error() {
    let mut tail = cut_inside_a_character();
    tail.push(b'\n');
    let dir = journal_with_tail("broken_character", &tail);

    let err = WorkStore::open(&dir).unwrap_err();
    assert!(
        matches!(&err, WorkError::Journal(text) if text.contains("line 3")),
        "{err}"
    );
    std::fs::remove_dir_all(&dir).ok();
}
