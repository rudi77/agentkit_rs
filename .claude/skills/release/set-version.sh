#!/usr/bin/env bash
# Setzt die agentkit-Version in den zwei Cargo.toml und den sechs Lockfiles.
# Aufruf aus der Repo-Wurzel: bash .claude/skills/release/set-version.sh 0.34.0-rc.2
# Ändert nur Dateien, committet nichts. Scheitert eine Prüfung, stellt es die
# acht Dateien wieder her und endet mit Exit 1.
set -euo pipefail

new_version="${1:-}"
if [[ ! "$new_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]]; then
  echo "Aufruf: $0 X.Y.Z oder X.Y.Z-rc.N (ohne führendes v)" >&2
  exit 2
fi
if [[ ! -f agentkit_app/Cargo.toml ]]; then
  echo "Bitte aus der Repo-Wurzel starten." >&2
  exit 2
fi
# Auch vorgemerkte Änderungen zählen: sie landeten sonst im Release-Commit.
if ! git diff --quiet HEAD --; then
  echo "Arbeitsverzeichnis oder Index hat Änderungen — erst sauber machen." >&2
  exit 1
fi

old_version="$(grep -m1 '^version' agentkit_app/Cargo.toml | cut -d'"' -f2)"
lib_version="$(grep -m1 '^version' agent_framework_rs/Cargo.toml | cut -d'"' -f2)"
if [[ "$old_version" != "$lib_version" ]]; then
  echo "agentkit_app ($old_version) und agent_framework_rs ($lib_version) haben verschiedene Versionen." >&2
  exit 1
fi
if [[ "$old_version" == "$new_version" ]]; then
  echo "Version ist schon $new_version." >&2
  exit 1
fi

crates=(agentkit_app agent_framework_rs agentkit_graph agentkit_swarm agentkit_viz agentkit_work)
manifests=(agentkit_app/Cargo.toml agent_framework_rs/Cargo.toml)
files=("${manifests[@]}")
for c in "${crates[@]}"; do files+=("$c/Cargo.lock"); done

# Bis alle Prüfungen bestanden sind, stellt jeder Abbruch den Stand von HEAD
# wieder her (der Baum war oben sauber, es geht also nichts verloren).
finished=0
restore_on_abort() {
  for f in "${files[@]}"; do rm -f "$f.tmp"; done
  if [[ $finished -eq 0 ]]; then
    git checkout HEAD -- "${files[@]}"
    echo "Abgebrochen — die acht Dateien sind wieder auf dem Stand von HEAD." >&2
  fi
}
trap restore_on_abort EXIT

# Ein CRLF-Checkout behält sein \r; verglichen wird ohne.
# Cargo.toml: nur die erste version-Zeile (die des [package]-Abschnitts).
for f in "${manifests[@]}"; do
  awk -v from="$old_version" -v to="$new_version" '
    { line = $0; cr = ""; if (sub(/\r$/, "", line)) cr = "\r" }
    !done && line == "version = \"" from "\"" { print "version = \"" to "\"" cr; done = 1; next }
    { print }
  ' "$f" > "$f.tmp"
  mv "$f.tmp" "$f"
done

# Lockfiles: die version-Zeile direkt unter name = "agentkit" bzw. "agentkit-app".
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

# Genau diese acht Dateien, je Datei die erwartete Zahl, und jede geänderte
# Zeile ist eine version-Zeile mit alter bzw. neuer Nummer.
expected="$(printf '%s\n' \
  "1 1 agent_framework_rs/Cargo.lock" "1 1 agent_framework_rs/Cargo.toml" \
  "2 2 agentkit_app/Cargo.lock" "1 1 agentkit_app/Cargo.toml" \
  "1 1 agentkit_graph/Cargo.lock" "1 1 agentkit_swarm/Cargo.lock" \
  "1 1 agentkit_viz/Cargo.lock" "1 1 agentkit_work/Cargo.lock")"
actual="$(git diff --numstat HEAD -- | awk '{print $1, $2, $3}' | sort)"
if [[ "$actual" != "$(sort <<< "$expected")" ]]; then
  echo "Unerwartete Änderung — erwartet 9 Zeilen in 8 Dateien:" >&2
  git diff --numstat HEAD -- >&2
  exit 1
fi
foreign="$(git diff -U0 HEAD -- | grep -E '^[-+][^-+]' | tr -d '\r' \
  | grep -vxE -e "-version = \"${old_version//./\\.}\"|\+version = \"${new_version//./\\.}\"" || true)"
if [[ -n "$foreign" ]]; then
  echo "Geänderte Zeilen, die keine Versionszeile sind:" >&2
  echo "$foreign" >&2
  exit 1
fi

# Passt jedes Lockfile noch zu seinem Manifest? --locked bricht sonst ab.
# --offline braucht den lokalen Cargo-Cache (ein vorheriger Build reicht).
for c in "${crates[@]}"; do
  if ! log="$(cd "$c" && cargo update --workspace --locked --offline 2>&1)"; then
    echo "Lockfile-Prüfung für $c gescheitert (cargo update --workspace --locked --offline):" >&2
    echo "$log" | tail -5 >&2
    exit 1
  fi
done

finished=1
echo "Version $old_version -> $new_version: 9 Zeilen in 8 Dateien, Lockfiles passen."
