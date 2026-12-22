---
name: release
description: Publish an agentkit release — a release candidate (vX.Y.Z-rc.N) or a stable release (vX.Y.Z). Set the version, commit and tag on main, wait for the release workflow, check the release and its assets, then hand over to rc-test. Use when an RC or release is to be built, tagged or published.
---

# Publish a release

A tag is public and stays. So the flow makes everything checkable before the
tag and undoes nothing after it. A candidate is tested with the skill
`rc-test`; this skill gets it there and turns a candidate that passed into the
stable release.

## 1. Clarify first

Tag and push only on an explicit request. Before the first write step, name
these points to the user and get them confirmed:

- **Candidate or stable, and which number.** Latest tags:
  `git tag --sort=-creatordate | head -5`. The next candidate counts `rc.N`
  up; a new minor version starts at `rc.1`. "Build a release" usually means
  the stable tag; ask when in doubt.
- **What goes in.** `gh pr list` shows open PRs; let the user decide for each
  whether it is merged first. What is new since the last tag:
  `git log --oneline --merges <last-tag>..origin/main`.
- **Stable only after a passed candidate.** The stable tag goes on the state
  of a candidate that got "can ship" from `rc-test`.
  `git diff <last-rc> origin/main -- . ':!website' ':!.claude'` must be empty
  before the version is set. If it is not, tag a new candidate first.

Then check the state. Work in a checkout where `main` is free: the primary
checkout with a clean tree, or a dedicated worktree on `main`
(`git switch main` fails while `main` is checked out in another worktree).

```
git fetch origin --tags
git switch main && git merge --ff-only origin/main && git status --short   # empty
git rev-parse HEAD origin/main              # the same commit twice
git tag -l vX.Y.Z-rc.N; git ls-remote --tags origin vX.Y.Z-rc.N   # both empty
gh run list --workflow ci.yml --commit "$(git rev-parse HEAD)"
```

The CI run for exactly this commit must be green. A red, running or missing
run is no state for a tag.

## 2. Set the version

```
bash .claude/skills/release/set-version.sh X.Y.Z-rc.N   # or X.Y.Z
```

The script changes the version in the two manifests and the lockfiles of the
crates listed in its `crates` array; that array is the only list. It aborts
and restores the files when anything but the expected version lines changes
or a lockfile no longer matches its manifest. It commits nothing. On Windows
git reports "LF will be replaced by CRLF"; that is the checkout.

## 3. Commit, push, tag

The release commit goes to `main` directly, without a PR; it contains only
the eight files. Commit and tag with the same identity as the requester's
other commits (see `CLAUDE.md`). Each step only if the previous one succeeded:

```
git commit -m "release: vX.Y.Z-rc.N" -- agentkit_app/Cargo.toml agent_framework_rs/Cargo.toml \
    agentkit_app/Cargo.lock agent_framework_rs/Cargo.lock agentkit_graph/Cargo.lock \
    agentkit_swarm/Cargo.lock agentkit_viz/Cargo.lock agentkit_work/Cargo.lock \
  && git push origin main \
  && git tag -a vX.Y.Z-rc.N -m "release: vX.Y.Z-rc.N" \
  && git push origin vX.Y.Z-rc.N
```

- First `main`, then the tag. The push to `main` starts `ci.yml`; `pages.yml`
  runs only for changes under `website/`.
- If the push to `main` is rejected (main moved on): do not rebase and push
  again. The chain stopped before `git tag`, so only the local release commit
  exists; drop it with `git reset --hard origin/main` after `git fetch origin`
  (the tree was clean before the script, so nothing else is lost) and go back
  to section 1, because the content of the release has changed.
- If no tag can be pushed from the environment: start the release workflow by
  hand, `gh workflow run release.yml -f tag=vX.Y.Z-rc.N --ref main`. The
  action puts the tag on the commit `main` points to when it starts. Right
  before, check `git ls-remote origin refs/heads/main` against the release
  commit; afterwards `git ls-remote --tags origin vX.Y.Z-rc.N` must point to
  the release commit. A foreign merge can land in between; then the release
  is wrong and the user decides. If the tag exists already, the workflow ends
  green without creating a release.

## 4. Wait for the build

The tag starts `.github/workflows/release.yml`:

```
gh run list --workflow release.yml --branch vX.Y.Z-rc.N
gh run watch <id> --exit-status
```

For a tag push the run is named after the tag (`--branch`). After a dispatch
use `--event workflow_dispatch` instead and check the commit.

Wait in the background, do not poll in a loop. Expected are 23 green jobs:

- the nine jobs of `ci.yml` as `CI / …`: seven crates, `Windows` and
  `viz-Frontend (node --check)`
- `build voll` and `build cli` for each of the five platforms (runners
  `ubuntu-latest`, `windows-latest`, `ubuntu-24.04-arm`, `macos-15-intel`,
  `macos-15`) and for the static musl build (`ubuntu-latest, musl`)
- `ctxman_rs (Tests + Paket)`
- `GitHub Release`, which starts only when all others are green. Check that
  `Attest release assets` succeeded before publication.

If a job fails, the tag stays. No tag is moved or deleted without an explicit
request. Fix the cause with a PR, then tag the next candidate.

## 5. Check the release

```
gh release view vX.Y.Z-rc.N --json isPrerelease,assets,body
```

- **Eighteen assets:** the twelve binaries `agentkit-linux-x86_64`,
  `agentkit-cli-linux-x86_64`, `agentkit-linux-aarch64`,
  `agentkit-cli-linux-aarch64`, `agentkit-windows-x86_64.exe`,
  `agentkit-cli-windows-x86_64.exe`, `agentkit-macos-x86_64`,
  `agentkit-cli-macos-x86_64`, `agentkit-macos-aarch64`,
  `agentkit-cli-macos-aarch64`, `agentkit-linux-x86_64-musl`,
  `agentkit-cli-linux-x86_64-musl`, plus
  `agentkit-examples.zip`, `agentkit-skills.json`, `agentkit-plugins.json`,
  `ctxman-<version>.crate`, `agentkit_setup.ps1` (the install docs pipe it
  from `releases/latest/download/`) and `SHA256SUMS` (one line per other
  asset). Earlier releases have no `agentkit_setup.ps1`; releases before
  v0.34.0-rc.3 have no `SHA256SUMS`; releases up to v0.34.0-rc.3 have no
  macOS or aarch64 binaries.
- **Checksums:** `action.yml`, the setup script and `agentkit --upgrade`
  refuse a download that does not match `SHA256SUMS`. Spot-check it:
  `gh release download vX.Y.Z-rc.N -p SHA256SUMS -p agentkit-skills.json`,
  then `grep agentkit-skills.json SHA256SUMS | sha256sum -c -`.
- **Build provenance:** GitHub stores the attestation separately, so the
  release still has eighteen assets. Verify both files from the checksum
  check against the expected release commit for a tag push or a manual
  dispatch. Replace `<commit>` with its full SHA.

  ```bash
  commit='<commit>'
  for file in SHA256SUMS agentkit-skills.json; do
    gh attestation verify "$file" --repo rudi77/agentkit_rs \
      --signer-workflow rudi77/agentkit_rs/.github/workflows/release.yml \
      --source-digest "$commit" || exit 1
  done
  ```

- **Pre-release:** a candidate must be `isPrerelease: true`, a stable release
  `false`. Only the stable one becomes `latest`, and `agentkit skills install
  NAME`, `plugins install NAME` and the setup script install from there.
- **Release notes:** GitHub generates them from the merged PRs. Check that the
  expected PRs are listed. Change the text only on request.

## 6. Afterwards

- **Candidate:** skill `rc-test` with this tag. Its verdict decides about the
  stable release.
- **Stable:** the website does not mention the new version by itself. A
  website PR ("state of vX.Y.Z") needs its own request, because `main`
  publishes the website at once (skill `pr-abschluss`). Update the skill
  `rc-test` after its run, as it asks for itself.

## 7. Report

1. Tag, commit and link to the release.
2. Workflow run with the result of the sixteen jobs.
3. Assets and pre-release status, as observed.
4. What was not checked, with the reason.
5. Next step: `rc-test` for a candidate, website PR for a stable release.

## Upkeep

After each release, before the session ends:

- If `release.yml` changes (jobs, assets, triggers), update sections 4 and 5
  and the expected numbers here.
- If a crate with its own version or lockfile is added, update `crates` and
  `expected` in `set-version.sh` and the file list of the commit in section 3.
- New pitfall: add it to the section where it occurred, with the sign that
  identifies it.
