//! Votes from one model response reach the CompletionActor in call order,
//! even with parallel tools on. Offline, with scripted `FakeLlm`s.

use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{Agent, Strategy};
use agentkit_swarm::{CompletionPolicy, CompletionReason, SwarmBuilder};
use std::sync::Arc;
use std::time::Duration;

fn agent(turns: Vec<Vec<Chunk>>) -> Agent {
    Agent::builder(Arc::new(FakeLlm::new(turns)))
        .strategy(Strategy::Plain)
        .parallel_tools(true)
        .retry_backoff_ms(0)
        .build()
}

/// One response approves and then withdraws: the latest vote (the
/// withdrawal) counts, so the proposal is not accepted.
#[test]
fn approval_and_withdrawal_in_one_response_apply_in_call_order() {
    // msg-1 is the initial task, so a's proposal is msg-2.
    let a = agent(vec![
        vec![Chunk::tool(
            0,
            "p",
            "swarm_propose",
            r#"{"proposal":"done"}"#,
        )],
        vec![Chunk::text("proposed")],
    ]);
    let b = agent(vec![
        vec![
            Chunk::tool(
                0,
                "v1",
                "swarm_vote",
                r#"{"proposal_id":"msg-2","approve":true}"#,
            ),
            Chunk::tool(
                1,
                "v2",
                "swarm_vote",
                r#"{"proposal_id":"msg-2","approve":false}"#,
            ),
        ],
        vec![Chunk::text("voted")],
    ]);
    let c = agent(vec![vec![Chunk::text("nothing to add")]]);
    let handle = SwarmBuilder::new("vote-order")
        .agent("a", a)
        .agent("b", b)
        .agent("c", c)
        .connect_bidirectional("a", "b")
        .connect_bidirectional("a", "c")
        .completion(CompletionPolicy::Consensus {
            required_approvals: 1,
        })
        .vote_window(Duration::from_millis(200))
        .max_idle(Duration::from_millis(800))
        .build()
        .unwrap()
        .start()
        .unwrap();
    handle.send_initial("a", "Finish and propose.").unwrap();
    let result = handle.join();

    assert_eq!(result.reason, CompletionReason::Idle);
    assert_eq!(result.proposals.len(), 1);
    assert!(result.proposals[0].approvals.is_empty(), "{result:?}");
    assert!(!result.proposals[0].accepted);
}
