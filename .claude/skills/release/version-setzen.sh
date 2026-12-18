#!/usr/bin/env bash
# Setzt die agentkit-Version in den zwei Cargo.toml und den sechs Lockfiles.
# Aufruf aus der Repo-Wurzel: bash .claude/skills/release/version-setzen.sh 0.34.0-rc.2
# Ändert nur Dateien, committet nichts. Scheitert eine Prüfung, stellt es die
# acht Dateien wieder her und endet mit Exit 1.
set -euo pipefail

neu="${1:-}"
if [[ ! "$neu" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]]; then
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

alt="$(grep -m1 '^version' agentkit_app/Cargo.toml | cut -d'"' -f2)"
alt_lib="$(grep -m1 '^version' agent_framework_rs/Cargo.toml | cut -d'"' -f2)"
if [[ "$alt" != "$alt_lib" ]]; then
  echo "agentkit_app ($alt) und agent_framework_rs ($alt_lib) haben verschiedene Versionen." >&2
  exit 1
fi
if [[ "$alt" == "$neu" ]]; then
  echo "Version ist schon $neu." >&2
  exit 1
fi

crates=(agentkit_app agent_framework_rs agentkit_graph agentkit_swarm agentkit_viz agentkit_work)
manifeste=(agentkit_app/Cargo.toml agent_framework_rs/Cargo.toml)
dateien=("${manifeste[@]}")
for c in "${crates[@]}"; do dateien+=("$c/Cargo.lock"); done

# Bis alle Prüfungen bestanden sind, stellt jeder Abbruch den Stand von HEAD
# wieder her (der Baum war oben sauber, es geht also nichts verloren).
fertig=0
aufraeumen() {
  for f in "${dateien[@]}"; do rm -f "$f.neu"; done
  if [[ $fertig -eq 0 ]]; then
    git checkout HEAD -- "${dateien[@]}"
    echo "Abgebrochen — die acht Dateien sind wieder auf dem Stand von HEAD." >&2
  fi
}
trap aufraeumen EXIT

# Ein CRLF-Checkout behält sein \r; verglichen wird ohne.
# Cargo.toml: nur die erste version-Zeile (die des [package]-Abschnitts).
for f in "${manifeste[@]}"; do
  awk -v alt="$alt" -v neu="$neu" '
    { z = $0; cr = ""; if (sub(/\r$/, "", z)) cr = "\r" }
    !done && z == "version = \"" alt "\"" { print "version = \"" neu "\"" cr; done = 1; next }
    { print }
  ' "$f" > "$f.neu"
  mv "$f.neu" "$f"
done

# Lockfiles: die version-Zeile direkt unter name = "agentkit" bzw. "agentkit-app".
for c in "${crates[@]}"; do
  f="$c/Cargo.lock"
  awk -v alt="$alt" -v neu="$neu" '
    { z = $0; cr = ""; if (sub(/\r$/, "", z)) cr = "\r" }
    z == "name = \"agentkit\"" || z == "name = \"agentkit-app\"" { print; nimm = 1; next }
    nimm && z == "version = \"" alt "\"" { print "version = \"" neu "\"" cr; nimm = 0; next }
    { nimm = 0; print }
  ' "$f" > "$f.neu"
  mv "$f.neu" "$f"
done

# Genau diese acht Dateien, je Datei die erwartete Zahl, und jede geänderte
# Zeile ist eine version-Zeile mit alter bzw. neuer Nummer.
erwartet="$(printf '%s\n' \
  "1 1 agent_framework_rs/Cargo.lock" "1 1 agent_framework_rs/Cargo.toml" \
  "2 2 agentkit_app/Cargo.lock" "1 1 agentkit_app/Cargo.toml" \
  "1 1 agentkit_graph/Cargo.lock" "1 1 agentkit_swarm/Cargo.lock" \
  "1 1 agentkit_viz/Cargo.lock" "1 1 agentkit_work/Cargo.lock")"
ist="$(git diff --numstat HEAD -- | awk '{print $1, $2, $3}' | sort)"
if [[ "$ist" != "$(sort <<< "$erwartet")" ]]; then
  echo "Unerwartete Änderung — erwartet 9 Zeilen in 8 Dateien:" >&2
  git diff --numstat HEAD -- >&2
  exit 1
fi
fremd="$(git diff -U0 HEAD -- | grep -E '^[-+][^-+]' | tr -d '\r' \
  | grep -vxE -e "-version = \"${alt//./\\.}\"|\+version = \"${neu//./\\.}\"" || true)"
if [[ -n "$fremd" ]]; then
  echo "Geänderte Zeilen, die keine Versionszeile sind:" >&2
  echo "$fremd" >&2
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

fertig=1
echo "Version $alt -> $neu: 9 Zeilen in 8 Dateien, Lockfiles passen."
