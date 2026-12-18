---
name: pr-abschluss
description: Bring a finished change all the way to a merged pull request — create the PR, have independent agents review it, fix findings, wait for CI, merge in the right order. Use when one or more PRs are to be created, reviewed or merged.
---

# Finishing a pull request

The flow takes a change from "done locally" to "on `main`". The user decides
which part of it the task covers: a tag, a merge to `main` and anything that
publishes the website need their explicit request.

## 1. Before the PR

The reviewer will ask these questions later. Answering them yourself first
saves a round:

- **What worked before, and does it still work?** For every change to a rule
  (search, resolution, order, filter), write down the cases that worked
  before and check whether they change.
- **Does the new test fail without the change?** And does it run on Linux?
  CI is Linux, and the file system there is case-sensitive.
- **Check scripts:** run them once with deliberately broken input. A script
  that reports "ok" on failure is worse than none.
- **Public repo:** go through the diff for local paths, host names and
  details about the machine's network (see `CLAUDE.md`).
- **Dependencies between branches:** documentation for a feature belongs in
  the same PR or is written only after that PR is merged. The website goes
  live with the merge to `main`.

Then: `cargo fmt`, tests and Clippy for every touched crate (commands in
`CLAUDE.md`); for changes to the agent core, also the dependent crates.

## 2. Create the PR

- One topic per PR, branch from `origin/main`.
- Title and text in English. The text has the sections "Why", "Change",
  "Tests" and "Not checked". "Tests" lists only what actually ran.
- `gh pr create --base main --head <branch>`. If a PR refers to another one,
  enter the number only once it exists.

## 3. Independent review

One fresh agent per kind of change (code, documentation, scripts), all
started at the same time. An agent gets the code, not your own assessment of
it. Every task includes:

- **Read only.** Change, commit, push or comment on GitHub nothing.
- **How it gets the content:** `git fetch origin`, then `gh pr diff <N>` and
  `git show origin/<branch>:<path>`. The working directory switches branches
  in the meantime.
- **What it measures against:** the intent from `gh pr view <N>`, plus
  `CLAUDE.md` and `CODING_GUIDELINES.md`; for the website
  `website/EDITORIAL_GUIDE.md`.
- **What it looks for**, specifically for this PR: cases that worked before;
  overlooked call paths; security consequences; whether the tests fail
  without the change; for documentation, every technical claim against the
  code.
- **Form of the findings:** file and line, what is wrong, a concrete
  scenario, and whether it is confirmed by reading or by running. Real bugs
  separate from minor points. No padding.
- **Cleanup:** create test files only in a temporary directory outside the
  repo and remove them at the end; name anything left behind in the report.

Codex reviews every PR on its own and again after every push. Before the
merge, read both places; `gh` fills in `{owner}` and `{repo}` itself:

```
gh api repos/{owner}/{repo}/issues/<N>/comments   # summary: status, commit_sha, has_any_findings
gh api repos/{owner}/{repo}/pulls/<N>/comments    # the findings on the lines
```

An empty list at the second place means "no findings" only if the summary at
the first one reports the state `completed` for the current commit.
Otherwise the review is still running.

## 4. Fix findings

- Fix every real finding or reject it with a reason. For every fixed bug, add
  a test that would have caught it, where that is possible with reasonable
  effort.
- A finding that concerns code on `main` and not the PR is reported and not
  changed along the way.
- After the push, wait for CI: `gh pr checks <N> --watch`. Only then touch
  the next branch.

## 5. Merge

- Order by dependency: first what others build on; documentation last.
- Before every merge, check `gh pr view <N> --json mergeable`; after every
  merge, the base of the remaining PRs changes.
- `gh pr merge <N> --merge`. You cannot approve your own PR; GitHub rejects
  that.
- Afterwards, pull `main` and run the tests of the touched crates on the
  merged state; look at the CI run on `main` and, for changes under
  `website/`, the Pages run.

## 6. Report

First, in one sentence, what is merged. Then, per PR, what the review found
and what came of it, and a numbered list of what remains open: things not
checked, rejected findings, leftover branches or files. Open points from
earlier reports stay in the list until they are done.
