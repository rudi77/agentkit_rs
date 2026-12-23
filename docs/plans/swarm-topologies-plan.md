# Implementation plan: swarm topologies, shared board and trees

Status: implemented (issue #556). Open: the comparison run with a real model (issue #558). The crate's
[README](../../agentkit_swarm/README.md) describes the result. Deviations from this plan:

- Working copies live in the swarm crate (`src/copies.rs`) instead of behind an interface in
  `agentkit_app`, and they are plain directories instead of Git worktrees. Git on a repository
  nobody checked could start its programs. Changes that do not fit stay in the copy, not on a branch.
- The agent core got two new methods for them, `CodingTools::in_workspace` and `git_query`.
- The board is off by default where members vote, so that a `mesh` works as before.

## Goal

A swarm is a group of agents that solves a large problem together, each taking a part of it. The
shape of the group depends on the problem: a network that debates, a chain of steps, a star around
a coordinator, a tree that keeps splitting the problem, or a pool of tasks.

- The orchestrator chooses the shape. The user can also prescribe it, for example to experiment.
- The core is not tied to code. Coding support is an addition for swarms that write files.

## Today

| Topic | Today | Gap |
|---|---|---|
| Shape | `mesh`, `kette` (chain), `stern` (star) or explicit pairs | All flat. A member can start neither `swarm` nor `task`. |
| End | One rule: a proposal needs a number of approvals (`CompletionPolicy::Consensus`) | A chain or a star has a natural decider, but still has to vote. |
| Execution | One OS thread per member, all in one process | None. |
| Private memory | Each member keeps its own history for the whole run | None. |
| Shared memory | The workspace, plus the knowledge graph if it is on | No view of who does what. Without the graph, findings travel only as messages. |
| Result without agreement | Status, statistics and a hint | Proposal texts and findings are lost. |
| User control | Free text in the task | No way to prescribe a swarm. |

## Design

A swarm is described by four parts: **members, connections, completion rule, board**. A topology is
a preset for the connections and the completion rule.

### Completion rules

| Rule | The swarm ends when | Result |
|---|---|---|
| `abstimmung` (vote) | a proposal has its quorum (unchanged) | the accepted proposal |
| `entscheider` (decider) | the named member submits the result | that member's text |
| `sammeln` (collect) | every member has submitted its part | all parts, one per member; the caller combines them |

| Topology | Connections | Default rule | Good for |
|---|---|---|---|
| `mesh` | everyone with everyone | vote | debate, review, decisions |
| `kette` | in order | decider: last member | fixed steps |
| `stern` | first member with all others | decider: first member | coordinator with specialists |
| `baum` (new) | none between siblings | collect | large problems that can be split |
| `pool` (new) | everyone with everyone | decider: first member, once no task is open | many independent tasks |
| explicit pairs | as given | vote | experiments |

An explicit rule always beats the default. `erforderliche_zustimmungen` implies a vote; combining it
with another rule is a soft error.

A member only gets the tools its rule needs, in line with the existing capability principle: without
a vote there is no `swarm_vote`, and with a decider only that member can submit the result. The
member prompt and the kickoff text have to follow the rule, because both mention voting today.

### Threads

One thread per member stays. Members mostly wait for the model, so separate processes would add
serialization, process management and budget synchronization for little gain. Processes become
interesting for several machines, crash isolation or stricter sandboxing; none of that is needed now.

### Memory in three layers

1. **Private:** the member's own history. It is never shared as a whole: that costs tokens and makes
   the members think alike.
2. **Swarm:** the new board. It lives as long as the swarm.
3. **Lasting:** the knowledge graph, unchanged.

The board holds short entries: `task`, `finding` or `question`, each with an ID, author, status and,
for tasks, an owner. The author comes from the closure, as with `swarm_send`. Text length and entry
count are capped. Members read it on demand; with each incoming message they get only a short note
about what changed since their last turn.

**Why not the graph's working layer?** It already carries shared findings when the graph is on. The
board differs in two ways: it holds the state of the work (open, taken, done), and it works in every
build and with the graph off. It does not replace the graph; lasting knowledge still goes there.

### Trees

A tree is a swarm whose members may start swarms themselves. Each level is an ordinary `swarm` call:
the parent waits, receives the collected parts and combines them. Every node decides on its own
whether to split its part further.

- **Depth:** 1 is today's behaviour. At the last level the `swarm` tool is not registered.
- **Shared budget:** depth alone is not enough. With 6 children per node, depth 3 already means
  6 + 36 + 216 = 258 agents. One counter for the whole tree caps the number of agents.
- **Tokens and model calls:** the existing limits count events on a swarm's bus. A nested swarm
  relays its events to its parent's bus, so the top limit should cover the whole tree. A test must
  prove that.
- **Stop:** the nested call uses the member's own `RunHandle`, so a stop reaches every level.
- **Identity:** members and swarms need a path such as `root/research/a`. Today swarm names count
  from 1 per tool, so two nested swarms would both be `swarm-1` in the trace.

Proposed defaults: depth 2, at most 3; at most 24 agents in the whole tree. These numbers are
estimates, to be checked in phase 7.

### Prescribing a swarm

`--swarm-spec FILE` reads the same JSON the tool accepts. Every field is optional. What the file
sets wins; the orchestrator fills in the rest. The flag also turns the tool on. There is one format
and one validation for both ways.

### Swarms that write files

Members share one workspace and can overwrite each other's changes. Writing swarms can optionally
give each member its own Git worktree. `agentkit_work` has the Git functions, but the swarm must not
depend on it, so `agentkit_app` injects them through a seam. Conflicts are reported to the caller and
never resolved silently.

## Phases

Each phase is one issue and one pull request, usable on its own. All tests run offline.

| Phase | Content | Done when |
|---|---|---|
| **1. Completion rules** | Vote and decider; per-topology defaults; proposal texts in every result | A chain ends with its last member and a star with its centre, both without a vote. A mesh behaves as before. A swarm that hits a limit returns the texts of its proposals. |
| **2. Board** | Board state, tools, change note, board in the result | Two members see each other's entries with the true author. Concurrent writes lose nothing. After an idle end the findings are in the result. |
| **3. Tree** | `baum`, collect rule, depth, shared agent cap, path IDs | A depth-2 tree returns every part. The last level has no `swarm` tool. The agent cap and the token limit hold across the tree. A stop ends all levels. |
| **4. Prescribed swarms** | `--swarm-spec FILE` | The file beats the model's values. A broken file stops the start with a clear message. |
| **5. Task pool** | `pool`: atomic claiming; the runtime wakes idle members while tasks are open | No task is taken twice. A failed member's task becomes open again. The swarm ends once all tasks are done. |
| **6. Worktrees** | Optional isolation for writing members | Two members change the same file without losing work; the conflict is reported. |
| **7. Measurement** | Compare single agent, sub-agents and each topology on the same tasks, coding and non-coding | Quality, tokens and time are recorded; defaults are adjusted. Related: #324. |

Phases 1 to 3 are the core. Phase 4 can move forward at any time after phase 1. Phase 7 should start
with a small version after phase 3, before pool and worktrees are built: if trees and boards do not
beat a single agent on some class of tasks, the later phases are not worth it.

### Where the changes land

- `agentkit_swarm/src/completion.rs`: new `CompletionPolicy` variants and a `CompletionReason` for
  results without a vote.
- `agentkit_swarm/src/runtime.rs`: rule validation, board state, waking idle members.
- `agentkit_swarm/src/tools.rs`, `message.rs`: tools per rule, board tools, kickoff text.
- `agentkit_swarm/src/dynamic.rs`: spec, presets, prompts, nesting. It has over 1,200 lines, so the
  spec and its validation move to their own module first, as a separate commit without behaviour change.
- `agentkit_app`: flag, config keys, `work_swarm.rs` (matches on `CompletionReason`), later worktrees.
- `agentkit_viz`: the new end reasons in phase 1, the board in phase 2, the tree in phase 3.
- READMEs in every phase; the public website when a phase is released.

The agent core (`agent_framework_rs`) should not need changes.

The member prompt speaks of files and line numbers today. Phase 1 reworks that text anyway and
should make it neutral. This is a prompt change, so it needs a check with a real model.

## Decisions needed

1. **New defaults for chain and star.** Existing tests expect a chain to end by vote. Recommendation:
   change the default and add an explicit `"abschluss": "abstimmung"` to those test specs. The
   assertions stay the same, but editing tests needs the maintainer's approval.
2. **Tree limits.** Recommendation: depth 2 by default, 3 at most, 24 agents in total.
3. **Rejections.** In a mesh of three, one approval wins even against one rejection. Recommendation:
   keep it for now and decide with the measurements.

## Separate issue

The vote window may close too early. `completion_loop_until` counts who has voted on *any* proposal,
so with competing proposals it can decide before everyone has voted on the winner. Found by reading
the code, not reproduced; it needs a failing test first.

## Out of scope

Several machines or processes, changing the topology of a running swarm, resuming a swarm after a
restart (long-lived work belongs in `agentkit_work`), and different models per member.
