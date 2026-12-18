#!/usr/bin/env bash
# Setzt die agentkit-Version in den zwei Cargo.toml und den sechs Lockfiles.
# Aufruf aus der Repo-Wurzel: bash .claude/skills/release/version-setzen.sh 0.34.0-rc.2
# Ändert nur Dateien, committet nichts. Endet mit Exit 1, wenn das Ergebnis
# nicht genau die erwarteten neun Zeilen in acht Dateien ändert oder ein
# Lockfile nicht mehr zu seinem Cargo.toml passt.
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
if ! git diff --quiet; then
  echo "Arbeitsverzeichnis hat ungespeicherte Änderungen — erst sauber machen." >&2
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

# Cargo.toml: nur die erste version-Zeile (die des [package]-Abschnitts).
for f in agentkit_app/Cargo.toml agent_framework_rs/Cargo.toml; do
  awk -v alt="$alt" -v neu="$neu" '
    !done && $0 == "version = \"" alt "\"" { print "version = \"" neu "\""; done = 1; next }
    { print }
  ' "$f" > "$f.neu" && mv "$f.neu" "$f"
done

# Lockfiles: die version-Zeile direkt unter name = "agentkit" bzw. "agentkit-app".
for crate in agentkit_app agent_framework_rs agentkit_graph agentkit_swarm agentkit_viz agentkit_work; do
  f="$crate/Cargo.lock"
  awk -v alt="$alt" -v neu="$neu" '
    $0 == "name = \"agentkit\"" || $0 == "name = \"agentkit-app\"" { print; nimm = 1; next }
    nimm && $0 == "version = \"" alt "\"" { print "version = \"" neu "\""; nimm = 0; next }
    { nimm = 0; print }
  ' "$f" > "$f.neu" && mv "$f.neu" "$f"
done

dateien="$(git diff --name-only | wc -l | tr -d ' ')"
zeilen="$(git diff --numstat | awk '{s += $1} END {print s + 0}')"
if [[ "$dateien" != "8" || "$zeilen" != "9" ]]; then
  echo "Erwartet: 9 Zeilen in 8 Dateien, geändert: $zeilen Zeilen in $dateien Dateien." >&2
  git diff --stat >&2
  exit 1
fi

# Passt jedes Lockfile noch zu seinem Manifest? --locked bricht sonst ab;
# --offline reicht, weil sich nur die eigenen Pakete ändern.
for crate in agentkit_app agent_framework_rs agentkit_graph agentkit_swarm agentkit_viz agentkit_work; do
  if ! (cd "$crate" && cargo update --workspace --locked --offline >/dev/null 2>&1); then
    echo "Lockfile von $crate passt nicht zu Cargo.toml (cargo update --workspace --locked)." >&2
    exit 1
  fi
done

echo "Version $alt -> $neu: 9 Zeilen in 8 Dateien, Lockfiles passen."
