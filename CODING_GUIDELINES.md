# Coding Guidelines

Binding guidelines for all Rust crates in this repo (`agent_framework_rs`, `ctxman_rs`). They add the **design principles** to the technical conventions in `CLAUDE.md` (language, build, sync without async, offline default): what should code look like here?

The principle above everything: **Simplicity is a feature.** The best code is the code that is never written; the second best is code you can read and understand in one pass from top to bottom.

## 1. Simplicity first

- Direct, procedural code beats indirection. A function that makes its flow visible is better than three layers that hide it.
- No design pattern for the pattern's sake. Positive example in the repo: `Strategy` is deliberately **only a system prompt preamble** (`src/agent.rs`), not a separate execution path with a trait hierarchy — even though one could "abstract it cleanly".
- When choosing between a clever and a boring solution, take the boring one.

## 2. Abstraction only on proven need

- **Rule of Three:** Abstract at the third concrete user, not at the first imagined one.
- A trait needs **at least two real implementations** to exist. Models: `Llm` (OpenAI + `FakeLlm`), ctxman's `CompactionModel`/`BlobStore`. A trait with one implementation "for later" is reduced back to a concrete type.
- When abstracting, do it at the **narrowest point**: small, synchronous traits with few methods — not broad interfaces that pass everything through.
- Generics only when they bring real benefit (e.g. `FnMut(AgentEvent)` sinks). When in doubt, concrete types.

## 3. Single Responsibility

- **One module = one topic, one function = one step.** Rule of thumb: if a function cannot be described in one sentence without "and", it gets split.
- Orchestrating functions (like `Agent::drive_inner`) call named steps instead of carrying domain logic inline. The ongoing untangling of `agent.rs` (Epic [#6](https://github.com/rudi77/agentkit_rs/issues/6)) is the yardstick: streaming, tool execution, history bookkeeping and cancellation check are each a separate, testable step.
- SRP here does **not** mean "a new file/struct hierarchy for every responsibility": a private function in the same module is the preferred first stage of separation. Only when a topic grows does it get its own module.
- No dogmatic line-count limits. The criterion is: can the block be understood and tested in isolation?

## 4. No over-engineering (YAGNI)

- No configurability without a concrete second use case. Every builder option, every flag must cover a real need — not a hypothetical one.
- No new dependencies without necessity. The offline/zero-TLS default of both crates is a feature; every dependency must respect it (optional feature gate) and earn its place.
- No async runtime, no channels/threads "in stock" — concurrency only where it is needed today (`std::thread::scope` for parallel tools is the pattern).
- Error handling in the right measure: soft errors as values (`Ok("ERROR: …")`), hard ones as `Err` — no custom error trait hierarchies as long as `String`/small enums suffice.

## 5. Readability and documentation

- Language convention: new and touched text in English, identifiers English; older German text is translated when it is changed (see `CLAUDE.md`).
- Comments explain the **why and the invariant**, never the what. Model from `agent.rs`: "Wird zu Beginn jedes Laufs überschrieben; ein explizites Zurücksetzen ist unnötig, da …" ("Overwritten at the start of every run; an explicit reset is unnecessary because …") — that is a good comment, because the code alone cannot show this reasoning.
- Doc comments on public APIs document **behavior and contracts**: error contract, event order, edge cases. Do not repeat the signature in prose.
- Code reads like the surrounding code: same comment density, same idioms, same naming.

## 6. Maintainability

- **Port fidelity:** agentkit is a structural 1:1 port of the Python original, ctxman of the C# service. Before every rework, check the counterpart; make deviations deliberately and document them in the respective README ("Bewusste Unterschiede …", i.e. deliberate differences) — never diverge silently.
- **Behavior contracts are API:** exit codes, event type strings, the stream/stdin behavior of the CLI, ctxman's golden fixtures. They are never changed in passing; the benchmark harness and the frontends depend on them.
- Keep changes small and individually traceable: one refactoring step per commit, never mix behavior and rework in the same commit.

## 7. Performance

- **Measure before optimizing.** There is a `bench` binary (`cargo run --bin bench --release --no-default-features`) — speculative optimizations without measurement are not merged.
- But basic hygiene costs nothing: no unnecessary clones in hot paths, `Arc` instead of a copy where things are shared (`ToolFn` is the pattern), pull allocations out of loops when it does not worsen readability.
- Readability beats micro-optimization. An optimization that complicates the code needs a measurement that justifies it — documented as a comment or in the commit.

## 8. Testability

- **Every new capability is testable offline** — in agentkit via scripted `FakeLlm` sequences (`src/testing.rs`), in ctxman via the orchestration/golden tests. No test touches the network; that stays so.
- A test checks **one behavior** and is readable as a specification. `ctxman_rs/tests/orchestration.rs` is the model: whoever reads the tests knows the intended behavior.
- Testability is the one legitimate reason to introduce an abstraction earlier than rule 2 allows — but via the **existing seams** (`Llm` trait, `FakeLlm`, event sink), not via new mock frameworks or extra indirection in production code.
- Golden fixtures are **never regenerated to make a test green** — a byte diff there means a behavior change that must be understood.

## Review checklist

Check briefly before every merge:

1. Could this work just as well with **less** code/abstraction?
2. Does every new abstraction have ≥ 2 real users today (or the testability reason from rule 8)?
3. Does every new/changed function describe itself in one sentence without "and"?
4. Are why-comments present where the code cannot show an invariant itself?
5. Python/C# counterpart checked, deviation documented?
6. Behavior contracts (events, exit codes, fixtures) untouched?
7. Offline tests (`--no-default-features` or the ctxman tests) green, new capability covered with `FakeLlm`?
8. Performance claims measured instead of assumed?
