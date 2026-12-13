//! Belegprüfung der Work-Promotion (#142): Eine Aussage aus einem Work-Item
//! wird nach bestandener Verifikation nur dann kanonisch, wenn ihre
//! Belegstelle wörtlich in einem Tool-Ergebnis des Versuchs steht.
//!
//! Offline: ein echter `CodingAgentExecutor` mit skriptiertem `FakeLlm`, ein
//! Graph im Speicher. Der „Promotionsschritt" ist `GraphGateway::promote` mit
//! allen Claim-IDs des Versuchs — genau das, was
//! `agentkit_work::graph::promote_after_completion` nach bestandener Policy tut.
#![cfg(all(feature = "work", feature = "graph"))]

use std::sync::{Arc, Mutex};

use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, ApproveFn, EventData};
use agentkit_app::work_graph::with_attempt_evidence;
use agentkit_app::{GraphAccess, GraphStore, WorkGraphAdapter};
use agentkit_graph::{GraphLayer, SELF_SOURCE};
use agentkit_work::{
    AgentExecutor, AgentWorkPackage, CodingAgentExecutor, ExecutorKind, GraphGateway,
    ProjectStatus, RunStatus, VerificationPolicy, WorkBudget, WorkEvent, WorkItem, WorkItemKind,
    WorkItemStatus, WorkProject, WorkRun, WorkStore, WorkSubmission, WorkToolCtx,
};

const DATEI_INHALT: &str = "Die Konstante MAX_RETRY steht auf fuenf Versuche.\n";

fn workspace(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "agentkit_app_work_graph_{name}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("notiz.txt"), DATEI_INHALT).unwrap();
    dir.to_str().unwrap().to_string()
}

fn item() -> WorkItem {
    WorkItem {
        id: "W-1".to_string(),
        run_id: "R-1".to_string(),
        title: "Konstante nachsehen".to_string(),
        description: "Lies notiz.txt und halte fest, was dort steht.".to_string(),
        kind: WorkItemKind::Analysis,
        status: WorkItemStatus::Running,
        priority: 5,
        seq: 1,
        required_role: None,
        dependencies: vec![],
        acceptance_criteria: vec![],
        verification_policy: VerificationPolicy::AutomatedTests {
            command: "true".to_string(),
        },
        verifies: None,
        claims_promoted: false,
        executor: ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: 3,
        updated_at_ms: 0,
    }
}

/// Ein Work-Store, in dem Versuch `A-1` von Item `W-1` läuft — `work_claim`
/// journalt die Claim-IDs an diesem Versuch.
fn work_store() -> Arc<WorkStore> {
    let store = WorkStore::in_memory();
    let events = [
        WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Testen".into(),
                workspace: ".".into(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget: WorkBudget::default(),
                git_isolation: false,
            },
        },
        WorkEvent::RunStarted {
            run: WorkRun {
                id: "R-1".into(),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: 0,
                completed_at_ms: None,
                base_revision: None,
                base_branch: None,
                completion_reason: None,
            },
        },
        WorkEvent::WorkItemCreated {
            item: WorkItem {
                status: WorkItemStatus::Pending,
                ..item()
            },
        },
        WorkEvent::WorkItemClaimed {
            item: "W-1".into(),
            agent: "worker-1".into(),
            attempt: "A-1".into(),
            lease_expires_ms: u64::MAX,
            at_ms: 0,
        },
    ];
    for event in events {
        store.submit(event).unwrap();
    }
    Arc::new(store)
}

/// Lässt einen Versuch `notiz.txt` lesen und dann `claims` (JSON-Array) über
/// `work_claim` melden; gibt Graph, Gateway und die Antwort von `work_claim`
/// nach dem Versuch zurück.
fn versuch_mit_aussagen(
    name: &str,
    claims: &str,
) -> (Arc<GraphStore>, Arc<dyn GraphGateway>, String) {
    let ws = workspace(name);
    let store = Arc::new(GraphStore::in_memory());
    let gateway: Arc<dyn GraphGateway> = Arc::new(WorkGraphAdapter {
        store: store.clone(),
        access: GraphAccess::project("agentkit", "work:demo/R-1", &[]),
        user: None,
    });
    let llm = FakeLlm::new(vec![
        vec![Chunk::tool(0, "r1", "read_file", r#"{"path":"notiz.txt"}"#)],
        vec![Chunk::tool(
            0,
            "c1",
            "work_claim",
            &format!(r#"{{"claims":{claims}}}"#),
        )],
        vec![Chunk::text("Erledigt.")],
    ]);
    let approve: ApproveFn = Arc::new(|_: &str| true);
    let executor = CodingAgentExecutor {
        llm: Arc::new(llm),
        approve,
        extra_tools: Some(with_attempt_evidence(None)),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::RunStrategy::default(),
    };
    let pkg = AgentWorkPackage {
        item: item(),
        objective: "Testziel.".to_string(),
        predecessor_artifacts: Vec::new(),
        previous_failures: Vec::new(),
        workspace: ws.clone(),
        max_steps: 10,
        graph_recall: None,
        remaining_wall_secs: None,
        read_roots: Vec::new(),
    };
    let ctx = WorkToolCtx {
        run_id: "R-1".to_string(),
        work_item_id: "W-1".to_string(),
        attempt_id: "A-1".to_string(),
        agent_id: "worker-1".to_string(),
        max_attempts: 3,
        artifacts_dir: std::path::Path::new(".agentkit").join("work-artifacts"),
        submission: Arc::new(Mutex::new(None::<WorkSubmission>)),
        project_id: "demo".to_string(),
        repository_revision: None,
        gateway: Some(gateway.clone()),
        verifies: None,
    };
    let mut antwort = String::new();
    executor
        .execute(&pkg, ctx, work_store(), &mut |ev| {
            if let EventData::ToolResult { name, result } = &ev.data {
                if name == "work_claim" {
                    antwort = result.clone();
                }
            }
        })
        .expect("der Versuch läuft durch");
    std::fs::remove_dir_all(&ws).ok();
    (store, gateway, antwort)
}

/// Der Promotionsschritt nach bestandener Policy: alle Claims des Versuchs.
fn promotion(store: &GraphStore, gateway: &Arc<dyn GraphGateway>) {
    let ids: Vec<String> = store.snapshot().claims().map(|c| c.id.clone()).collect();
    assert!(!ids.is_empty(), "work_claim hat nichts festgehalten");
    gateway
        .promote(&ids)
        .expect("eine unbelegte Aussage ist kein Fehlschlag der Promotion");
}

/// Die Ebene der Aussage mit dem Subjekt `subject`.
fn ebene(store: &GraphStore, subject: &str) -> GraphLayer {
    let index = store.snapshot();
    let entity = index
        .entities()
        .find(|e| e.canonical_name == subject)
        .unwrap_or_else(|| panic!("keine Entity '{subject}'"))
        .id
        .clone();
    let claim = index
        .claims()
        .find(|c| c.subject == entity)
        .expect("Aussage zum Subjekt");
    claim.layer
}

#[test]
fn erfundene_aussage_mit_erfundener_belegstelle_wird_nicht_kanonisch() {
    let (store, gateway, _) = versuch_mit_aussagen(
        "erfunden",
        r#"[{"subject":"Mond","predicate":"besteht aus","object":"Käse",
             "excerpt":"Der Mond besteht nachweislich aus Käse."}]"#,
    );
    let index = store.snapshot();
    let quelle = index.sources().next().expect("die Aussage hat eine Quelle");
    assert_eq!(
        quelle.source_type, SELF_SOURCE,
        "unbelegt heißt: eigene Aussage"
    );
    assert_eq!(
        quelle.tool_call_id.as_deref(),
        Some("W-1/A-1"),
        "die Work-Provenance bleibt trotzdem erhalten"
    );
    drop(index);

    promotion(&store, &gateway);
    assert_ne!(ebene(&store, "Mond"), GraphLayer::Canonical);
}

#[test]
fn aussage_mit_belegstelle_aus_dem_versuch_wird_kanonisch() {
    let (store, gateway, _) = versuch_mit_aussagen(
        "belegt",
        r#"[{"subject":"MAX_RETRY","predicate":"steht auf","object":"fuenf",
             "excerpt":"Konstante MAX_RETRY steht auf fuenf Versuche"},
            {"subject":"Mond","predicate":"besteht aus","object":"Käse",
             "excerpt":"Der Mond besteht nachweislich aus Käse."}]"#,
    );
    promotion(&store, &gateway);
    assert_eq!(ebene(&store, "MAX_RETRY"), GraphLayer::Canonical);
    // Dieselbe Promotion lässt die unbelegte Nachbaraussage vorläufig.
    assert_ne!(ebene(&store, "Mond"), GraphLayer::Canonical);
}

/// `work_claim` sagt dem Modell je Aussage, ob sie belegt ist — wie
/// `"evidence"` bei `graph_remember` —, damit es noch im selben Versuch
/// nachbessern kann.
#[test]
fn work_claim_meldet_je_aussage_ob_sie_belegt_ist() {
    let (store, _, antwort) = versuch_mit_aussagen(
        "rueckmeldung",
        r#"[{"subject":"MAX_RETRY","predicate":"steht auf","object":"fuenf",
             "excerpt":"Konstante MAX_RETRY steht auf fuenf Versuche"},
            {"subject":"Mond","predicate":"besteht aus","object":"Käse",
             "excerpt":"Der Mond besteht nachweislich aus Käse."}]"#,
    );
    let index = store.snapshot();
    let id_von = |name: &str| {
        let entity = &index
            .entities()
            .find(|e| e.canonical_name == name)
            .unwrap()
            .id;
        index
            .claims()
            .find(|c| &c.subject == entity)
            .unwrap()
            .id
            .clone()
    };
    let (belegt, unbelegt) = (id_von("MAX_RETRY"), id_von("Mond"));

    let zeile = antwort.lines().last().unwrap_or_default();
    let json: serde_json::Value =
        serde_json::from_str(zeile).unwrap_or_else(|e| panic!("{e}: {antwort}"));
    assert_eq!(json["evidence"][&belegt], true, "{antwort}");
    assert_eq!(json["evidence"][&unbelegt], false, "{antwort}");
    assert!(
        json["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("wörtliches Zitat"),
        "{antwort}"
    );
}
