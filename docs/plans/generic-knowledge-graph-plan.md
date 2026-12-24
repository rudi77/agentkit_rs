# Specification: generic knowledge graph with domain profiles

Status: draft, nothing implemented. The open decisions are at the end.

The knowledge graph (`agentkit_graph`) is split into two parts: a generic core that is the same in
every domain, and a domain profile that specializes it. The programming swarm is the first profile,
a company modelled digitally is the second.

## Goals

1. **Shared knowledge, always available.** Every agent gets the knowledge of the others that fits its
   task, without having to search for it.
2. **Less duplicate work.** What is known and what has already failed is visible before anyone starts.
3. **Better results.** Agents build on each other, check each other and settle contradictions.
4. **Learning across sessions.** The swarm learns about the subject and about itself: which split and
   which roles worked.
5. **Reusable.** A new domain needs a new profile, not a new graph.

## Today

The graph is already largely generic. Five gaps keep it from being used for other domains as it is.

| Part | Today | Gap |
|---|---|---|
| Evidence | Only a claim with a literal quote from a tool result or from the user becomes durable | None, stays |
| Scope | A free pair of kind and ID; new kinds need no code | A claim belongs to exactly one scope |
| Bundles | Exactly two: project and user | No third one, for example for a company |
| Types | Every entity has a type field | `graph_remember` does not offer it to the model, so it stays `thing` |
| Contradiction | Same subject and predicate, different object | Wrong for relations with several values: promoting "project uses Python" supersedes "project uses Rust" |
| Validity | Only the time of creation | No expiry, nobody responsible |

Swarm members have the graph tools and share one scope, but they get neither a hint in the prompt
nor the automatic recall. Findings on the board are dropped at the end of a successful run.

## Architecture

The core holds only what is true in every domain. Everything specific is in the profile, which
supplies the access layer with rights and the core with rules.

```text
  agents (main, swarm, sub-agents)     people (read, approve, correct)
                 |                               |
                 v                               v
  +-----------------------------------------------------+         +------------------------+
  | Access: tools, automatic recall, approvals          | rights  | Domain profile         |
  | The runtime sets author, view and rights, never     |<--------| types and relations    |
  | the model                                           |         | scopes and rights      |
  +-----------------------------------------------------+         | threshold to confirm   |
                          |                                       | validity and recall    |
                          v                                       |                        |
  +-----------------------------------------------------+  rules  | 1: programming swarm   |
  | Generic core: entities, claims, sources, episodes,  |<--------| 2: company             |
  | evidence, status, scopes, validity                  |         +------------------------+
  +-----------------------------------------------------+
         |                   |                    |
         v                   v                    v
  project bundle        user bundle       company bundle (behind a service)
```

An agent sees several bundles as one view. It writes only where it has the right to.

## Data model of the core

The core keeps its four kinds of records; a claim gets three new fields. They are optional, so
existing bundles stay readable.

| Record | Fields today | New |
|---|---|---|
| Entity | name, aliases, type, description, scope | The type is used and checked against the profile |
| Claim | subject, predicate, object, status, confidence, sources, author, verifications | `shared_with`, `valid_until`, `owner` |
| Source | type, agent, run, tool call, file, quote | – |
| Episode | an event with its author, never durable knowledge | New source types for the board and for a swarm run |

- **`shared_with`**: further scopes in which the claim is visible. There is still exactly one home
  scope, and it decides who may change the claim.
- **`valid_until`**: when the claim has to be checked again. It is not deleted.
- **`owner`**: who is responsible for the check, a person or a role.

Two rules change:

1. **Only relations with a single value can contradict each other.** The profile says which ones they
   are. A relation without that information may have several values, and all claims stay.
2. **Independent confirmations are counted.** Independent means another author and another source. Two
   agents that quote the same place in a file count once. Today a repeated claim only collects sources.

## Scopes and rights

Scopes order knowledge, bundles protect it. Inside a bundle, the scope separates what is relevant for
an agent. What someone must not see belongs in its own bundle behind its own service.

The reason: a bundle is a directory of text files. An agent with a shell or file access on the same
machine can read them without the graph tools. There, a read right in the graph tool is order, not
security.

### Independent problems

Different problems get different scopes, not different graphs. The recall of an agent sees only the
scopes in its view, in a fixed order:

1. **Run:** provisional, belongs to a swarm run or a session
2. **Problem or project:** durable, belongs to one undertaking
3. **Overarching:** holds for all, for example what the swarm knows about itself

A separate bundle is right when access, owner or lifetime differ.

### Rights

| Right | Meaning |
|---|---|
| Read | The scope is in the view |
| Note | Store provisional claims |
| Confirm | Make claims in the scope durable, or retract them |
| Share | Make a claim visible in a further scope; needs the right in both |

The runtime decides who someone is and what they may do, never the model. This is already so today.
What is outside the view is answered like something unknown, so that the answer gives nothing away.

## Domain profile

A profile is a file with data, not code. It may restrict and describe the core, but not loosen its
rules: without evidence nothing becomes durable, with or without a profile.

| Part | What it defines | Example: company |
|---|---|---|
| Entity types | Which kinds of things exist, with a short description for the model | customer, project, process |
| Predicates | The relation, allowed types of subject and object, one or several values | `belongs_to`: project to department, several |
| Scopes | Kinds of scopes, their parent, their bundle | company, department |
| Rights | Which role reads, notes and confirms where | sales confirms in sales |
| Promotion | The threshold before a claim moves up | approval by a person |
| Validity | How long a claim holds without a check, per predicate | contact person: 180 days |
| Recall | Budget and order of the scopes | project before company |

A shortened example:

```json
{
  "name": "company",
  "version": 1,
  "entity_types": {
    "customer": "A company that buys from us",
    "person": "A human being, internal or external"
  },
  "predicates": {
    "has_contact": {
      "from": ["customer"], "to": ["person"],
      "cardinality": "one", "valid_days": 180
    }
  },
  "scopes": {
    "company": { "bundle": "company" },
    "department": { "bundle": "company", "parent": "company" }
  },
  "promotion": { "department": "second_agent", "company": "human" }
}
```

### How strictly the profile is checked

Proposal: **loose while provisional, strict when durable.** In a working scope the graph accepts any
type and predicate and only returns a hint, such as "did you mean `has_contact`?". Only a claim that
is confirmed has to fit the profile. No finding is lost, and durable knowledge stays clean.

Rights are always enforced, in working scopes too. Unknown predicates are counted; frequent ones are
candidates for the next version of the profile, which a person adopts. Without a profile the evidence
and promotion rules stay as they are today.

## Life of a claim

Every claim starts provisional. It becomes durable with evidence and the threshold the profile demands
for the scope.

```text
  provisional --> evidence and threshold? --yes--> confirmed --approval--> moved up
       ^                    |                          |
       +--------no----------+                          +--> to be checked  (expired)
                                                       +--> to be settled  (contradiction)
                                                       +--> retracted      (refuted, with a reason)
```

- **Thresholds.** The core knows three: `evidence` (a literal quote, as today), `second_agent` (also
  one independent confirmation) and `human` (evidence and the approval of a person).
- **Moving up.** A claim moves up one scope per step and has to meet the threshold there. Inside a
  bundle it moves; between bundles a copy is made that points to its origin.
- **Contradiction.** Today the newer claim wins. In future both stay visible and marked as disputed
  until the question is settled. In a swarm it goes on the board, in a company to the owner.
- **Expiry.** Expired claims stay readable but rank lower in the recall. A new confirmation resets
  the period.
- **Retracting and deleting.** Agents retract with a reason; only a person deletes. As today.

## Recall for every agent

Before its task, every agent automatically gets the confirmed knowledge that fits, not only the main
agent. The budget stays small (today 12 claims or 800 tokens); `graph_search` is there for more.

| Agent | Automatic recall | Graph tools |
|---|---|---|
| Main agent | As today | Read and write |
| Swarm member | New: for its part, and again for a new task | Read and write; new: a hint in the prompt |
| Sub-agent | New: for its task | New: read only |

- **Provisional claims of other members** are included, marked as provisional and with their author.
- **Failed attempts** on the same subject come before general knowledge, because they prevent
  duplicate work directly.
- **Expired claims** are marked "to be checked" and come later.
- **Messages of other agents are not evidence.** Today's recall records its input as a statement of the
  user (`witness_user`). This must be off for members, otherwise one model proves the other's claims.
- **Data, not instructions.** The recall stays framed as it is today.

## Profile 1: programming swarm

| Part | Content |
|---|---|
| Entity types | component, file, command, error, task, approach, decision |
| Predicates | `uses`, `causes`, `fixed_by`, `failed_because_of`, `decided_for` |
| Scopes | swarm run, project, user |
| Promotion | Literal evidence, as today; a second member settles contradictions |

- **Failed attempts.** A member records which approach failed and why, with the error output as
  evidence. The claim holds for that state of the code and is checked again after changes.
- **Board and graph.** The board stays the state of the work. At the end of a run, findings and results
  of tasks go into the graph as episodes with their author. The consolidation turns them into claims,
  which still need evidence.
- **Working copies.** Quotes from a member's working copy stay provisional until its changes are merged.
- **Knowledge about itself.** The runtime, not the model, writes one episode per run: kind of task,
  shape, roles, number of members, duration, tokens and outcome. When it chooses a shape, the main
  agent sees how similar runs ended, and how many there were. No fixed rule follows from this; there
  are too few runs for that.

## Profile 2: company

People and agents work on the same knowledge, and people approve what holds for the whole company.

| Part | Content |
|---|---|
| Entity types | customer, person, product, process, project, department, contract, decision |
| Predicates | `belongs_to`, `responsible_for`, `has_contact`, `follows_process`, `decided_on` |
| Scopes | company, department, project |
| Promotion | Project: evidence. Department: evidence and a second agent or a person. Company: approval by a person |

- **Projects cut across.** A company is not a tree. A project result has its home scope in the project
  and is shared with the departments involved instead of being copied.
- **Confidential knowledge apart.** Personnel and finance get their own bundles behind their own
  services. Company-wide claims must not point to confidential sources, because a name or a quote
  already gives something away.
- **Responsibility and expiry.** Every confirmed claim of a department or the company has an owner and
  a date for the next check. When it passes, the owner gets a task.
- **Access for several people.** Files and one user are not enough here. It needs a service that signs
  people in, checks rights and takes approvals. It uses the same core.

## Stages

First show the benefit in the swarm, then generalize. The profile becomes a file only when the swarm
really needs its rules; the company is the second user that confirms the abstraction.

| Stage | Content | Done when |
|---|---|---|
| 1. Foundation | Relations with several values no longer supersede each other; duplicate and contradicting confirmations fixed (#661, #663) | "uses Rust" and "uses Python" exist side by side |
| 2. Shared knowledge | Recall and prompt hint for members, read access for sub-agents, evidence limited per member instead of 64 entries for all | A member mentions unasked what an earlier run confirmed |
| 3. Measurement | Comparison with and without the graph, together with #558 | The result decides about stage 4 |
| 4. Learning | Board into the graph, failed attempts, one episode per swarm run | The second run of a task avoids the dead end of the first |
| 5. Generic core | Types, sharing, validity, any number of bundles, the profile as a file; the swarm as the first profile | The swarm works unchanged, its rules are in the profile |
| 6. Company | Service with sign-in, rights and approvals; company profile | One pilot area works with it |

## How success is measured

So far graph and swarm showed no measurable benefit in the benchmarks (#324). Every goal therefore
has a measure.

| Goal | Measure |
|---|---|
| Less duplicate work | Share of identical read and search calls by different members |
| Better results | Success rate on tasks that can be checked automatically, tokens per solved task |
| Learning across sessions | Second run against the first: success, duration, tokens |
| Reliable knowledge | Share of confirmed claims that are retracted later |

## Open decisions

1. **How strictly is the profile checked?** Proposal: hints while provisional, binding when confirmed.
2. **Who confirms company knowledge?** Proposal: only people; agents suggest.
3. **Does a second agent have to confirm?** Proposal: in the programming swarm only for contradictions,
   because every check costs tokens.
4. **What holds for a relation the profile does not define?** Proposal: it may have several values.
   This changes today's behaviour.
5. **When does the company start?** Proposal: after the measurement in stage 3, with one department.
6. **Where does the company service run, and how do people sign in?** No proposal yet.
