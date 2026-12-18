#!/usr/bin/env bash
# Sets the agentkit version in the two Cargo.toml files and the six lockfiles.
# Run from the repo root: bash .claude/skills/release/set-version.sh 0.34.0-rc.2
# Changes files only, commits nothing. If a check fails, it restores the
# eight files and exits 1.
set -euo pipefail

new_version="${1:-}"
if [[ ! "$new_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]]; then
  echo "Usage: $0 X.Y.Z or X.Y.Z-rc.N (without leading v)" >&2
  exit 2
fi
if [[ ! -f agentkit_app/Cargo.toml ]]; then
  echo "Run from the repo root." >&2
  exit 2
fi
# Staged changes count too: they would end up in the release commit.
if ! git diff --quiet HEAD --; then
  echo "Working tree or index has changes — clean up first." >&2
  exit 1
fi

old_version="$(grep -m1 '^version' agentkit_app/Cargo.toml | cut -d'"' -f2)"
lib_version="$(grep -m1 '^version' agent_framework_rs/Cargo.toml | cut -d'"' -f2)"
if [[ "$old_version" != "$lib_version" ]]; then
  echo "agentkit_app ($old_version) and agent_framework_rs ($lib_version) have different versions." >&2
  exit 1
fi
if [[ "$old_version" == "$new_version" ]]; then
  echo "Version is already $new_version." >&2
  exit 1
fi
if [[ -n "$(git tag -l "v$new_version")" ]]; then
  echo "Tag v$new_version exists already — pick the next number." >&2
  exit 1
fi

crates=(agentkit_app agent_framework_rs agentkit_graph agentkit_swarm agentkit_viz agentkit_work)
manifests=(agentkit_app/Cargo.toml agent_framework_rs/Cargo.toml)
files=("${manifests[@]}")
for c in "${crates[@]}"; do files+=("$c/Cargo.lock"); done

# Until all checks pass, every abort restores the state of HEAD (the tree was
# clean above, so nothing is lost).
finished=0
restore_on_abort() {
  for f in "${files[@]}"; do rm -f "$f.tmp"; done
  if [[ $finished -eq 0 ]]; then
    git checkout HEAD -- "${files[@]}"
    echo "Aborted — the eight files are back at HEAD." >&2
  fi
}
trap restore_on_abort EXIT

# A CRLF checkout keeps its \r; lines are compared without it.
# Cargo.toml: only the first version line (the one of the [package] section).
for f in "${manifests[@]}"; do
  awk -v from="$old_version" -v to="$new_version" '
    { line = $0; cr = ""; if (sub(/\r$/, "", line)) cr = "\r" }
    !done && line == "version = \"" from "\"" { print "version = \"" to "\"" cr; done = 1; next }
    { print }
  ' "$f" > "$f.tmp"
  mv "$f.tmp" "$f"
done

# Lockfiles: the version line right below name = "agentkit" or "agentkit-app".
for c in "${crates[@]}"; do
  f="$c/Cargo.lock"
  awk -v from="$old_version" -v to="$new_version" '
    { line = $0; cr = ""; if (sub(/\r$/, "", line)) cr = "\r" }
    line == "name = \"agentkit\"" || line == "name = \"agentkit-app\"" { print; take_next = 1; next }
    take_next && line == "version = \"" from "\"" { print "version = \"" to "\"" cr; take_next = 0; next }
    { take_next = 0; print }
  ' "$f" > "$f.tmp"
  mv "$f.tmp" "$f"
done

# Exactly these eight files, the expected count per file, and every changed
# line is a version line with the old or the new number.
expected="$(printf '%s\n' \
  "1 1 agent_framework_rs/Cargo.lock" "1 1 agent_framework_rs/Cargo.toml" \
  "2 2 agentkit_app/Cargo.lock" "1 1 agentkit_app/Cargo.toml" \
  "1 1 agentkit_graph/Cargo.lock" "1 1 agentkit_swarm/Cargo.lock" \
  "1 1 agentkit_viz/Cargo.lock" "1 1 agentkit_work/Cargo.lock")"
actual="$(git diff --numstat HEAD -- | awk '{print $1, $2, $3}' | sort)"
if [[ "$actual" != "$(sort <<< "$expected")" ]]; then
  echo "Unexpected change — expected 9 lines in 8 files:" >&2
  git diff --numstat HEAD -- >&2
  exit 1
fi
foreign="$(git diff -U0 HEAD -- | grep -E '^[-+][^-+]' | tr -d '\r' \
  | grep -vxE -e "-version = \"${old_version//./\\.}\"|\+version = \"${new_version//./\\.}\"" || true)"
if [[ -n "$foreign" ]]; then
  echo "Changed lines that are not version lines:" >&2
  echo "$foreign" >&2
  exit 1
fi

# Does every lockfile still match its manifest? --locked aborts otherwise.
# --offline needs the local Cargo cache (one earlier build is enough).
for c in "${crates[@]}"; do
  if ! log="$(cd "$c" && cargo update --workspace --locked --offline 2>&1)"; then
    echo "Lockfile check failed for $c (cargo update --workspace --locked --offline):" >&2
    echo "$log" | tail -5 >&2
    exit 1
  fi
done

finished=1
echo "Version $old_version -> $new_version: 9 lines in 8 files, lockfiles match."
