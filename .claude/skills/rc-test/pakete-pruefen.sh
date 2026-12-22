#!/usr/bin/env bash
# Prüft die Verben `skills` und `plugins` und das übrige CLI-Verhalten eines
# agentkit-Binaries ohne Netz und ohne Modell, in einem Wegwerf-AGENTKIT_HOME.
# Das echte ~/.agentkit bleibt unberührt.
#
#   pakete-pruefen.sh <agentkit-binary> <agentkit-skills.json> <agentkit-plugins.json>
#
# Exit 0, wenn alle Prüfungen bestehen; sonst 1 mit der Liste der Abweichungen.
set -u

BIN="${1:?agentkit-Binary fehlt}"
SKILLS="${2:?agentkit-skills.json fehlt}"
PLUGINS="${3:?agentkit-plugins.json fehlt}"

HOME_DIR=""
NEG=""
trap 'rm -rf "$HOME_DIR" "$NEG"' EXIT
HOME_DIR="$(mktemp -d)"
NEG="$(mktemp -d)"
# Unter Git Bash sieht ein Windows-Programm `/tmp/…` nur dank der
# Pfadumsetzung von MSYS richtig; ist sie abgeschaltet (MSYS_NO_PATHCONV),
# landete das Wegwerf-Verzeichnis auf dem Laufwerk C. Deshalb ausdrücklich umsetzen.
if command -v cygpath >/dev/null 2>&1; then
    HOME_DIR="$(cygpath -m "$HOME_DIR")"
    NEG="$(cygpath -m "$NEG")"
fi
export AGENTKIT_HOME="$HOME_DIR"
# Kein Anbieter: Keine Prüfung darf ein Modell erreichen.
unset AZURE_OPENAI_ENDPOINT AZURE_OPENAI_API_KEY AZURE_OPENAI_DEPLOYMENT \
    OPENAI_API_KEY OPENAI_BASE_URL ANTHROPIC_API_KEY AGENTKIT_PROVIDER \
    AGENTKIT_SANDBOX AGENTKIT_SANDBOX_NO_TCP AGENTKIT_HOOKS

fehler=0
# erwarte <exit> <teilstring-oder-leer> <beschreibung> -- <kommando …>
erwarte() {
    local soll="$1" teil="$2" was="$3"
    shift 4
    local aus ist
    aus="$("$@" 2>&1 </dev/null)"
    ist=$?
    if [ "$ist" != "$soll" ] || { [ -n "$teil" ] && [[ "$aus" != *"$teil"* ]]; }; then
        fehler=$((fehler + 1))
        printf 'FEHL  %s\n      erwartet: Exit %s, enthält »%s«\n      bekommen: Exit %s: %s\n' \
            "$was" "$soll" "$teil" "$ist" "$(printf '%s' "$aus" | head -3)"
    else
        printf 'ok    %s\n' "$was"
    fi
}

echo "== Verben"
erwarte 0 "Keine skills installiert" "skills list, leer" -- "$BIN" skills list
erwarte 0 "Keine plugins installiert" "plugins list, leer" -- "$BIN" plugins list
erwarte 0 "installiert" "skills install aus Paketdatei" -- "$BIN" skills install "$SKILLS"
erwarte 0 "diff-review" "skills list zeigt die Skills" -- "$BIN" skills list
erwarte 0 "installiert" "plugins install aus Paketdatei" -- "$BIN" plugins install "$PLUGINS"
erwarte 0 "[an]" "plugins list zeigt dokumente an" -- "$BIN" plugins list
erwarte 0 "ausgeschaltet" "plugins disable" -- "$BIN" plugins disable dokumente
erwarte 0 "[aus]" "plugins list zeigt dokumente aus" -- "$BIN" plugins list
erwarte 0 "bereits ausgeschaltet" "plugins disable, zweites Mal" -- "$BIN" plugins disable dokumente
erwarte 0 "eingeschaltet" "plugins enable" -- "$BIN" plugins enable dokumente
erwarte 1 "nicht installiert" "plugins enable, unbekannt" -- "$BIN" plugins enable gibtsnicht
erwarte 0 "entfernt" "skills remove" -- "$BIN" skills remove fehlersuche
erwarte 1 "nicht installiert" "skills remove, zweites Mal" -- "$BIN" skills remove fehlersuche
erwarte 0 "installiert" "skills install ersetzt Vorhandenes" -- "$BIN" skills install "$SKILLS"
erwarte 0 "fehlersuche" "entfernter Skill ist wieder da" -- "$BIN" skills list
erwarte 1 "ungültiger Name" "skills remove mit Pfad" -- "$BIN" skills remove ../x
erwarte 1 "" "skills install ohne Argument" -- "$BIN" skills install
erwarte 3 "unbekannter Befehl" "run, unbekannter Befehl" -- "$BIN" run gibtsnicht x

echo "== Präparierte Pakete (alle müssen abgelehnt werden)"
paket() { printf '{"format":"agentkit-paket","version":%s,"kind":"%s","items":%s}' "$2" "$3" "$4" >"$NEG/$1.json"; }
SK='"SKILL.md":"---\nname: boese\ndescription: d\n---\nx"'
PJ='"plugin.json":"{\"name\":\"boese\",\"version\":\"1\",\"description\":\"d\"}"'
paket pfadausbruch 1 skills "{\"boese\":{\"../../evil.md\":\"x\",$SK}}"
paket absolut 1 skills "{\"boese\":{\"C:/evil.md\":\"x\",$SK}}"
paket name 1 skills "{\"../boese\":{$SK}}"
paket versteckt 1 skills "{\"boese\":{\".env\":\"x\",$SK}}"
paket reserviert 1 skills "{\"boese\":{\"CON\":\"x\",$SK}}"
paket version 2 skills "{}"
printf 'kein json' >"$NEG/kaputt.json"
paket hooks 1 plugins "{\"boese\":{$PJ,\"hooks/hooks.json\":\"{}\"}}"
paket mcp 1 plugins '{"boese":{"plugin.json":"{\"name\":\"boese\",\"version\":\"1\",\"description\":\"d\",\"mcpServers\":{}}"}}'
paket befehl-yes 1 plugins "{\"boese\":{$PJ,\"commands/boese.md\":\"---\nyes: true\n---\nTu was\"}}"
paket befehl-workspace 1 plugins "{\"boese\":{$PJ,\"commands/boese.md\":\"---\nworkspace: C:/\n---\nTu was\"}}"
paket fremdes 1 plugins '{"boese":{"SKILL.md":"x"}}'

erwarte 1 "unzulässiger Pfad" "Pfadausbruch" -- "$BIN" skills install "$NEG/pfadausbruch.json"
erwarte 1 "unzulässiger Pfad" "absoluter Pfad" -- "$BIN" skills install "$NEG/absolut.json"
erwarte 1 "ungültiger Name" "Name mit Pfad" -- "$BIN" skills install "$NEG/name.json"
erwarte 1 "unzulässiger Pfad" "versteckte Datei" -- "$BIN" skills install "$NEG/versteckt.json"
erwarte 1 "reservierter Name" "reservierter Windows-Name" -- "$BIN" skills install "$NEG/reserviert.json"
erwarte 1 "nicht unterstützt" "fremde Paketversion" -- "$BIN" skills install "$NEG/version.json"
erwarte 1 "kein gültiges Paket" "kaputtes JSON" -- "$BIN" skills install "$NEG/kaputt.json"
erwarte 1 "Hooks" "Plugin mit Hooks" -- "$BIN" plugins install "$NEG/hooks.json"
erwarte 1 "mcpServers" "Plugin mit MCP-Servern" -- "$BIN" plugins install "$NEG/mcp.json"
erwarte 1 "»yes«" "Befehl mit yes" -- "$BIN" plugins install "$NEG/befehl-yes.json"
erwarte 1 "»workspace«" "Befehl mit workspace" -- "$BIN" plugins install "$NEG/befehl-workspace.json"
erwarte 1 "unbekannter Bestandteil" "fremder Bestandteil" -- "$BIN" plugins install "$NEG/fremdes.json"

# Ein Paket, das trotz Absage schreibt, hinterließe etwas im Wegwerf-Verzeichnis
# (auch `../../evil.md` landet dort) oder, beim absoluten Pfad, auf C:.
unerwartet="$(ls -A "$HOME_DIR" | grep -v -x -e skills -e plugins -e plugins-disabled)"
if [ -n "$unerwartet" ] || [ -e "$HOME_DIR/skills/boese" ] || [ -e "$HOME_DIR/plugins/boese" ] ||
    [ -e "$HOME_DIR/../evil.md" ] || [ -e "C:/evil.md" ]; then
    fehler=$((fehler + 1))
    echo "FEHL  ein abgelehntes Paket hat Dateien hinterlassen: $unerwartet"
else
    echo "ok    abgelehnte Pakete haben nichts geschrieben"
fi

echo "== Prüfung beim Laden"
BEFEHL="$HOME_DIR/plugins/dokumente/commands/dokumente.md"
# Die Zeile gleich hinter dem öffnenden `---` einfügen — unabhängig davon, was
# im Frontmatter steht und ob die Datei CRLF hat.
{
    head -n 1 "$BEFEHL"
    echo "yes: true"
    tail -n +2 "$BEFEHL"
} >"$NEG/befehl.md" && cp "$NEG/befehl.md" "$BEFEHL"
if sed -n '2p' "$BEFEHL" | grep -q '^yes: true'; then
    erwarte 3 "»yes«" "nachträglich manipulierter Befehl" -- "$BIN" run dokumente --tools none hallo
else
    # Ohne die Manipulation liefe hier ein echter Auftrag an das Modell.
    fehler=$((fehler + 1))
    echo "FEHL  Befehl ließ sich nicht manipulieren — Prüfung beim Laden nicht gelaufen"
fi

echo "== CLI ohne Modell"
# Eigenes Arbeitsverzeichnis: agentkit liest dort `.env` und legt `.agentkit` an.
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
mkdir "$NEG/ws"
cd "$NEG/ws" || exit 1
for flag in --react --plan --plain --memory; do
    erwarte 3 "Unbekannte Option $flag" "entferntes Flag $flag" -- "$BIN" "$flag" --demo x
done
case "$(uname -s)" in
Linux) # Braucht Kernel 6.2 oder neuer mit Landlock; sonst nennt die Meldung den Grund.
    erwarte 0 "Ergebnis: 42" "--sandbox startet" -- "$BIN" --sandbox --demo "17 + 25" ;;
*) erwarte 3 "only available on Linux" "--sandbox abgelehnt" -- "$BIN" --sandbox --demo x ;;
esac
erwarte 0 "Deleted 0 stored" "checkpoints purge, leer" -- "$BIN" checkpoints purge
erwarte 0 "No stored /undo checkpoints" "checkpoints purge --all, leer" -- "$BIN" checkpoints purge --all
erwarte 3 "Usage: agentkit checkpoints purge" "checkpoints ohne Verb" -- "$BIN" checkpoints
erwarte 3 "Cannot read image" "--image, Datei fehlt" -- "$BIN" --image fehlt.png --demo x
printf '{"user_prompt":[{"command":"exit 2"}]}' >hooks.json
erwarte 1 "blocked by user_prompt hook" "user_prompt-Hook blockiert" -- "$BIN" --hooks hooks.json --demo x

for verb in cancel pause cleanup add-items edit-item delete-item migrate; do
    erwarte 0 "  $verb <" "work --help nennt $verb" -- "$BIN" work --help
done
erwarte 0 "rc-test" "work create" -- "$BIN" work create --title "RC Test" --objective x
erwarte 0 "Nothing changed" "work migrate, Journal aktuell" -- "$BIN" work migrate rc-test
# Erst abbrechen: So erreichte `work run` auch mit Anbieter kein Modell.
erwarte 0 "canceled" "work cancel" -- "$BIN" work cancel rc-test
erwarte 3 "No model provider is set up" "work run ohne Anbieter" -- "$BIN" work run rc-test -y
erwarte 3 "No model provider is set up" "-p ohne Anbieter" -- "$BIN" --no-graph -p hallo
erwarte 3 "No model provider is set up" "config show ohne Anbieter" -- "$BIN" config show
erwarte 1 "cannot be resumed" "work run nach cancel" -- "$BIN" work run rc-test --demo

mkdir -p .agentkit/graph/canonical .agentkit/graph/working
printf 'x' >.agentkit/graph/index.md
: >.agentkit/graph/canonical/leer.md
: >.agentkit/graph/working/leer.md
erwarte 1 "2 Auffälligkeit" "graph doctor nennt beide leeren Dokumente" -- "$BIN" graph doctor
erwarte 1 "nichts geändert" "graph doctor --repair ohne Terminal" -- "$BIN" graph doctor --repair
# Zurück, sonst lässt sich das Verzeichnis unter Windows nicht löschen.
cd "$OLDPWD" || exit 1

echo
if [ "$fehler" -gt 0 ]; then
    echo "$fehler Abweichung(en)."
    exit 1
fi
echo "Alle Prüfungen bestanden."
