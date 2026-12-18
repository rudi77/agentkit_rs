# Editorial guide for the AgentKit wiki and blog

This guide describes how the public AgentKit documentation and the blog are
written. It records the way of working of the jointly revised website. The
goal is that readers understand a technical relationship, choose a suitable
feature and can reproduce an example themselves.

## 1. Scope and mandatory reading

**Read this guide in full before you update wiki content or draft, write or
revise a blog post.** It also applies to overviews, preview texts, page titles,
descriptions and tables of contents. Afterwards, check the finished text
against the checklist at the end.

"Wiki" here means the public documentation under `website/`: home page,
feature overview, architecture, design principles and getting started.
Separately requested wiki content follows the same editorial rules.
The blog lives under `website/blog/`. Technical references and internal
planning documents keep their respective purpose; they are not rewritten
automatically with every website change.

Public pages and blog posts stay **English** unless the task asks for another
language. Internal notes follow the language convention in the root `CLAUDE.md`.
Names of APIs, flags, files and events stay unchanged.
In published text, use the project spelling `agentkit`.

The reading instruction is anchored in the root `AGENTS.md` and the root `CLAUDE.md`.
It is a working instruction for assistants that follow these files;
a Markdown document alone cannot technically enforce the behavior of arbitrary
tools. The editorial rules are maintained only here.

## 2. Audience and explanatory stance

Write for technically interested readers who can handle files, commands and
basic programming concepts but do not know AgentKit yet. Do not assume
knowledge of the internal crates, the actor model, MCP or context
management.

An introduction starts with a task the reader can follow: understanding a
function, investigating a test failure or resuming a longer piece of work.
Only once it is clear what happens does the reader get the internal names.
A Rust implementation analysis may assume more, but must name this prior
knowledge at the start.

The guiding question while writing is: **What does the reader need to know at
this point so that the next step makes sense?** Answer this question in the
text instead of sending readers from term to term.

## 3. Writing style

### Tone and word choice

- Write factually, accessibly and like a colleague explaining a process.
- Use concrete verbs: the agent reads a file, the tool returns text, the
  worker stores an attempt. Name the acting part each time.
- Use short to medium-length sentences. A longer sentence makes sense when it
  explains a relationship clearly; brevity is not an end in itself.
- Develop one main idea per paragraph. Connect paragraphs through their content.
- Use direct address for instructions. A restrained "we" fits an example
  worked through together. Do not invent personal experiences,
  measurements or author experiences.
- Introduce technical terms at their first use. For example, explain an
  artifact as a result file for later work steps and a quorum value as the
  required number of votes.
- Describe the reasons, consequences and relevant limits of a decision.
  Mark assumptions explicitly as assumptions.

### What to avoid

- Marketing language such as "revolutionary", "seamless", "powerful" or "blazing fast"
  when no concrete, supported statement stands behind it.
- Self-praise such as "boring on purpose", "that's the whole story" or "honestly,
  that's all there is to it". Such sentences do not replace an explanation.
- Recurring contrast formulas such as "not X, but Y", "X, not Y" or
  "This isn't about X. It's about Y." Explain differences directly through behavior.
- Chains of abstractions such as "watermark-driven, byte-stable, actor-based
  orchestration" without previously introduced terms and an example.
- Artificially chopped sentences, rhetorical questions with an immediate short
  answer, and always the same groups of three or closing formulas.
- Unsupported absolutes: "always safe", "no failure is possible", "every crate
  is offline by default", "the only extension point".
- Caution notes that only list hypothetical risks. Explain limits
  where they actually affect use or interpretation.

What matters is the clarity of the whole text. Mechanically replacing
individual suspicious-sounding words is not enough.

### Before and after

**Too abstract:**

> ctxman provides watermark-driven garbage collection with content-addressed
> externalization and byte-stable rendering.

**Explanatory:**

> Reading many files adds more text to the next model request. ctxman can save
> large tool results outside the prompt and leave a reference in their place.
> The agent can retrieve the saved content when it needs it again.

After that, the term "externalization" and the concrete thresholds can be
introduced, if this section needs them.

**Too sweeping:**

> The agent can die; the work state doesn't.

**Traceable:**

> The work runtime records completed items and active attempts in a journal.
> After an interruption, it uses those records to determine what remains to
> be done. Changes already made by an interrupted command may still be present.

## 4. Structure of an explanation

This order is a good starting point:

1. **Task or problem:** What does someone want to achieve?
2. **Required concept:** Which idea must be understood for it?
3. **Concrete flow:** Who does what, and which information goes where?
4. **Example and graphic:** A small input, a command or code, plus
   ideally a diagram or screenshot (see section 7).
5. **Result:** What is produced, and what can be concluded from it?
6. **Consequences and limits:** When does this help, which costs or restrictions
   are relevant?
7. **Further reading:** A targeted link to the next step or to the source.

This order is an aid, not a mandatory sequence of seven
subheadings. For small changes, a few paragraphs are enough. Write
transitions only where they explain why the next topic follows.

## 5. Structure of the wiki pages

Each page answers its own reader question. Avoid repeating the same complete
feature catalog on every page.

| Page type | Reader question | Structure |
|---|---|---|
| Home page | What is AgentKit, and where do I start? | Explain a concrete activity, show a small entry point, offer suitable deeper pages. |
| Getting started | How do I get a first run working? | Prerequisites, installation, demo, model configuration, first file, result, typical errors, optional extensions. |
| Feature overview | Which capability do I need for my task? | Organize by tasks; per feature, explain purpose, small example, activation and important limits. |
| Architecture | How does a request flow through the system? | Model/tool flow first, then events and integration; crate names and dependencies afterwards as orientation. |
| Design principles | Why is it implemented this way? | Explain the decision with an example, name reasons and tradeoffs, describe the contribution to maintainability. |

Longer pages get a table of contents with working anchors.
Headings should name content or activity, such as "Registering tools"
or "Manage a growing conversation". Existing anchors stay
reachable even when headings are reworded.

A getting-started page first walks through one simple path completely. Extensions
such as Graph, Swarm and Work follow only afterwards. A minimal guide does not
need to show every option; the full reference is linked where appropriate.

## 6. Structure of a blog post

A blog post develops a technical relationship in more depth than the
feature overview. It has a clear question and a continuous example.

### Recommended skeleton

1. **Precise title:** Describes what readers will understand. No artificial
   time promises such as "everything in five minutes".
2. **Metadata:** Actual publication date, plus a revision date for substantive
   revisions; relevant version, if checked.
3. **Introduction:** A concrete situation and the relationship the article
   explains with it. Briefly name scope and assumed knowledge.
4. **Orientation:** A table of contents for longer articles.
5. **Basic mechanism:** Explain the simplest flow completely.
6. **Worked example:** Keep input, processing and result together.
7. **Deeper dive:** Only then introduce implementation details, variants and related
   components. Always relate back to the explained example.
8. **Assessment:** Name benefit, effort, limits and open questions concretely.
9. **Conclusion:** Briefly bring together the insights gained and link suitable
   next steps. No new topics and no sweeping promises.

The existing article
[`Following a task through the agent loop`](blog/anatomy-of-an-agent-loop.html)
shows this approach: tool request, return of the result, runnable
Rust code, transfer to file changes, and then context and
collaboration. It is an editorial example, not an unchangeable
template for every future article.

A post about context management does not need to introduce all crates again.
Link foundations that are already explained. Promise follow-up articles only if they
are actually planned and part of the task. Use reading times only if
they were plausibly derived from the current text; otherwise leave them out.

## 7. Code, commands, tables and diagrams

### Examples must be reproducible

- Name prerequisites: installed programs, model access, features,
  working directory and required input files.
- Label Bash and PowerShell separately as soon as the syntax differs.
  A Windows path does not belong uncommented in a general example.
- Name placeholders explicitly and explain what to replace them with.
- Provide complete examples with manifest, imports and start command,
  or link them directly. Mark excerpts and pseudocode as such.
- After the example, explain the expected result and its meaning. Describe output
  as actually observed only if the example was run.
- JSON must be copyable without explanatory comments; mark commented formats
  explicitly as JSONC or as a schematic representation.
- Distinguish the demo and fake model from the real model. A scripted
  tool call proves the runtime's behavior for this sequence, not the
  ability of a real model to choose the right tool.
- Run checks that fit the example. No real model calls or
  paid actions just for an unnecessary documentation check.

### Use graphics as an integral part of the explanation

Graphics are an important element of the website and should be used actively.
Many readers understand a flow or structure faster through an image
than through several paragraphs. So for every concept you explain, check
whether a diagram or screenshot shows it better. Pages and posts about architecture,
flows or collaboration of components usually contain at least
one graphic.

Choose the kind of graphic by the question it should answer:

| Reader question | Suitable graphic |
|---|---|
| What does the system talk to, who calls it? | System diagram (context) |
| Which parts exist, who uses whom? | Component diagram |
| In which order do messages flow? | Sequence diagram |
| What does the result actually look like? | Screenshot of a real run |

Graphic and text complement each other: the running text explains reasons and consequences,
the graphic shows structure and order. A graphic does not replace the explanatory
paragraph, and a paragraph should not merely describe what the graphic already
shows.

Rules for every graphic:

- Label arrows: "requests", "returns" or "depends on". A diagram
  with the wrong arrow direction is more misleading than a clear paragraph.
- A numbered caption explains what is shown and what was
  simplified or left out.
- Every statement of the graphic is checked against the code like text (section 8).
- Few elements per graphic; better two simple diagrams than one
  overloaded one.
- Screenshots show real runs and are not edited, except for
  cropping.

Technically, diagrams are written into the page as inline SVG. The classes
in `assets/style.css` (`svg.figure-svg`, `box`, `box-accent`, `box-teal`,
`arrow`, `arrow-dash`, `lifeline`, `frame` and others) make them follow
light and dark mode. Templates are in `architecture.html` and in the
blog posts. Screenshots belong in `assets/`. Simple `<pre>` diagrams
remain possible for small sketches. Do not introduce a new
build dependency for graphics.

Tables suit real comparisons: situation, suitable feature,
additional benefit. Lists suit steps or short references.
The explanatory relationship stays running text.

## 8. Factual accuracy and sources

Check statements against the current implementation and its configuration.
Older wiki pages, comments and planning documents can be outdated.
Use CodeGraph for code orientation if the repository is indexed.
Distinguish implemented behavior, planned features and assumptions.

Statements that especially need checking:

- default values versus hard upper limits and values set by the user;
- offline testability versus default builds and release features;
- direct, optional and indirect dependencies;
- file tool limits versus shell and MCP processes;
- resuming stored state versus undoing external effects;
- voting, self-checking and independent verification;
- losslessly stored originals versus possibly lossy
  summaries.

Performance statements name the measurement setup, comparison, version or
state, and the limits of the statement. Framework overhead with a fake model
proves neither the latency nor the success rate of a real coding task.
Do not carry old numbers into a new post without checking them.

Link the matching source file, reference or measurement directly at the
related section. Use relative links for local website pages.
Current guides can point to `main`; a historical analysis should
reference a specific commit or tag where needed.

## 9. Editorial references

The articles named by the user serve as orientation for the didactic
approach:

- [The Big LLM Architecture Comparison](https://magazine.sebastianraschka.com/p/the-big-llm-architecture-comparison)
- [The State of LLM Reasoning Model Inference](https://magazine.sebastianraschka.com/p/state-of-llm-reasoning-and-inference-scaling)

What matters is the step-by-step structure, foundations explained early, concrete
examples, comparable side-by-side comparisons and the assessment of results.
Wording and examples for AgentKit are written independently.
The articles are not evidence for AgentKit features. Rereading them is
not required for routine changes; this guide contains the rules that apply
permanently.

## 10. Workflow and acceptance

### Before writing

1. Read this guide and `website/README.md`.
2. Read the affected pages including links and preview texts.
3. Set the reader question, required prior knowledge and one carrying example.
4. Check technical statements, options and numbers against the current state.

### When revising

Reorder the content where needed instead of only smoothing sentences. Keep technical details
or move them deliberately into a linked reference. Size the scope by the
reader question; neither cut necessary intermediate steps nor expand every paragraph
into a complete foundations course.

For blog changes, align `<title>`, meta description, visible title and preview texts
in `blog/index.html` and `index.html`. Keep the publication date;
for a substantial revision, add the actual revision date.
Keep existing URLs and section anchors. For an unavoidable
rename, provide redirects or compatible anchors.

### Checklist before handing in

- [ ] The text answers a concrete reader question.
- [ ] Technical terms are introduced before they are needed for understanding.
- [ ] Paragraphs explain flows and reasons; feature lists do not replace them.
- [ ] The tone is natural and precise, without marketing formulas and contrast slogans.
- [ ] Concepts, flows and structures are explained with graphics where it helps;
  every graphic has labeled arrows and a caption.
- [ ] Examples name prerequisites, inputs, start command and result.
- [ ] Facts, version information and numbers were checked; uncertainty is named.
- [ ] Source links lead to the matching reference or implementation.
- [ ] Title, description, table of contents and preview texts fit together.
- [ ] Local links and fragments work; existing anchors are kept.
- [ ] HTML structure is valid; every page has exactly one main heading.
- [ ] Affected pages were viewed in wide and narrow view;
  long commands and tables cause no horizontal page overflow.
- [ ] Copyable examples were checked appropriately; examples that were not run
  are not presented as tested.
- [ ] The final report names changes, checks and remaining limits.

For pure spelling fixes, targeted checks are enough. New runnable
examples and larger reworks need correspondingly more thorough checking.
The technical guide for preview and publishing is in
[`README.md`](README.md). A text revision is not an automatic
request to publish; follow the respective task.
