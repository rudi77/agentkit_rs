//! The work dispatcher runs a peer review (`VerificationPolicy::PeerReview`)
//! on its single-agent executor, also when no swarm is available.
#![cfg(feature = "work")]

use std::sync::Arc;

use agentkit::llm::Chunk;
use agentkit::new_cancel;
use agentkit_app::DispatchingExecutor;
use agentkit_work::{AgentExecutor, CodingAgentExecutor, PeerReviewRequest};

#[test]
fn dispatcher_forwards_the_peer_review_to_the_single_agent() {
    let ws = std::env::temp_dir().join(format!(
        "agentkit_app_work_peer_review_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&ws).unwrap();
    let dispatcher = DispatchingExecutor {
        single: CodingAgentExecutor {
            llm: Arc::new(agentkit::testing::FakeLlm::new(vec![vec![Chunk::text(
                "Looks right.\nVERDICT: APPROVED",
            )]])),
            approve: Arc::new(|_: &str| false),
            extra_tools: None,
            cancel: new_cancel(),
            dry_run: false,
            shell_timeout: 30,
            project_instructions: false,
            system_extra: None,
            agent_setup: None,
            protect_paths: Vec::new(),
            allow_read: Vec::new(),
            strategy: agentkit::RunStrategy::default(),
        },
        swarm: None,
    };
    let req = PeerReviewRequest {
        prompt: "Review the result.".to_string(),
        workspace: ws.to_string_lossy().to_string(),
        read_roots: Vec::new(),
        max_steps: 5,
    };

    let answer = dispatcher.peer_review(&req, &mut |_| {});

    assert_eq!(answer.as_deref(), Ok("Looks right.\nVERDICT: APPROVED"));
    std::fs::remove_dir_all(&ws).ok();
}
