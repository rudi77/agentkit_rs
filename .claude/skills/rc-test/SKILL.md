---
name: rc-test
description: Einen agentkit-Release-Kandidaten bauen lassen, auf diesem Rechner installieren und durchtesten — offline und mit echtem Modell. Verwenden, wenn ein RC oder Release getestet, abgenommen oder vor einem stabilen Tag geprüft werden soll.
---

# Release-Kandidat testen

Ziel ist eine belegte Antwort auf eine Frage: Kann dieser Kandidat als stabiler
Release raus? Dafür zählt, was beobachtet wurde. Jede Zeile im Bericht nennt
entweder ein Ergebnis oder sagt ausdrücklich „nicht getestet“.

Dieser Skill wird nach jedem Durchlauf nachgezogen, siehe „Pflege“ am Ende.

## 1. Vorher klären

- **Kandidat oder stabiler Release?** Vor dem Taggen die Versionsnummer
  nennen und bestätigen lassen. „Einen Release bauen“ meint in der Regel den
  stabilen Tag, nicht den nächsten Kandidaten.
- **Was ist neu?** `git log --oneline --merges <letzter-tag>..origin/main`. Der
  Kern des Tests sind die Änderungen seit dem letzten Kandidaten; die Liste in
  Abschnitt 5 ist der feste Sockel, nicht das ganze Programm.
- **Offene PRs:** `gh pr list`. Für jeden entscheiden lassen, ob er in den
  Kandidaten gehört. Nichts stillschweigend draußen lassen.
- **Version, commit, tag:** skill `release`. It sets the version, creates
  commit and tag `vX.Y.Z-rc.N` on `main` and checks build and assets. Tag and
  push only on an explicit request.

## 2. Build and assets

Belong to the skill `release` (sections 4 and 5): green jobs, complete assets,
`SHA256SUMS`, build provenance, pre-release status. If someone else tagged, run
that check once before installing.

## 3. Installieren

`scripts/agentkit_setup.ps1 -Version <tag> -NoCompletions`.

- **Ohne Installation:** `gh release download <tag> -D <leeres Verzeichnis>`,
  dort `sha256sum -c SHA256SUMS`, dann die Binaries direkt aufrufen (unter Linux
  und macOS vorher `chmod +x`).
- **Laufende Sitzungen:** Das Skript bricht mit „agentkit is running“ ab,
  wenn die installierte Exe selbst läuft. Ein agentkit aus einem anderen
  Verzeichnis (etwa eine TUI-Sitzung aus `target\release`) stört nicht. Eine
  laufende Sitzung gehört dem Nutzer und wird nicht beendet: ihn bitten, sie zu
  schließen, oder ohne Installation testen.
- `~/.agentkit/config.json` darf sich durch die Installation nicht ändern.
- Danach `agentkit --version` prüfen.

## 4. Netz prüfen, bevor ein Modell gefragt wird

```
pwsh .claude/skills/rc-test/netz-pruefen.ps1 -Minutes 2
```

Meldet das Skript Ausfälle des Endpunkts bei erreichbarer Kontrolle, sind
„Netzwerkfehler“ in den folgenden Läufen kein Befund gegen den Kandidaten. Dann
entweder warten oder die Modell-Tests ausdrücklich als „wegen Netz nicht
bestätigt“ führen.

Kennzeichen im Fehlertext: `os error 10060` ist ein gescheiterter
TCP-Verbindungsaufbau, es wurde nie HTTP gesprochen. Ein `HTTP 4xx` dagegen ist
eine Antwort des Anbieters und gehört untersucht.

Das Skript liest den Endpunkt aus `AZURE_OPENAI_ENDPOINT`, sonst aus
`OPENAI_BASE_URL`; für andere Anbieter `-Endpoint HOST` angeben. `agentkit config
show` nicht ganz ausgeben: Es zeigt die letzten vier Zeichen der Keys. Meldet es, dass der Name nicht auflösbar ist oder die
Kontrolle nie erreichbar war, ist nichts gemessen — dann mit `-Control` ein
anderes Ziel wählen.

Stand 27.11.2026: Auf dem Testrechner lief der Verkehr zum Endpunkt über ein
VPN und fiel dort im Wechsel rund 90 s aus, während direkt geroutete Ziele
erreichbar blieben. agentkit gibt nach etwa 65 s auf (drei Verbindungsversuche).

## 5. Fester Sockel

### Ohne Modell

```
bash .claude/skills/rc-test/pakete-pruefen.sh "$(which agentkit)" <skills.json> <plugins.json>
```

Das Skript arbeitet in einem Wegwerf-`AGENTKIT_HOME` und prüft die Verben
`skills` und `plugins`, präparierte Pakete, die Prüfung beim Laden und das
CLI ohne Modell: entfernte Flags, `--sandbox` je Plattform, `checkpoints purge`,
`--image`, Hooks, `work`, `graph doctor`. Erwartet ist „Alle Prüfungen
bestanden“. Für jede Variante (voll und cli) und unter Linux/WSL laufen lassen.

Dazu von Hand:

- **cli-Variante:** `--version`, und `--tui` muss mit „kein TUI“ abweisen
  (Exit 1).
- **TUI:** starten, mit `--demo` „17 + 25“ fragen, mit zweimal Ctrl+D beenden;
  braucht eine echte Konsole (Abschnitt 6).
- **`graph doctor --repair` am Terminal:** in einem Wegwerf-Workspace mit
  `.agentkit/graph/index.md` und einem leeren `.md` unter `canonical/`. „n“
  ändert nichts, „j“ benennt es in `.md.broken` um.
- **`--upgrade`, nur auf einer Kopie der Binary:** `--memory --upgrade` und
  `--upgrade --memory` enden mit Exit 3. `--upgrade 0.33.0` (Release ohne
  `SHA256SUMS`) bricht ab. Danach ist der Hash der Kopie jeweils unverändert.
- **Trace:** `--demo --trace DIR "17 + 25"` schreibt je ein `run_manifest` und
  `run_outcome`.
- **`pack`:** `agentkit skills pack agentkit_app/skills` und `plugins pack
  agent_framework_rs/examples/dokumente/plugin agentkit_app/plugins/coding` mit den Release-Assets
  vergleichen. Unter Windows weichen Dateien mit CRLF im Checkout ab; das ist
  der Checkout, kein Fehler von `pack`.
- **MCP-Server:** `printf '/mcp\n/mcp retry weg\n/exit\n' | agentkit --repl
  --demo --no-graph --mcp-config DATEI`. In DATEI steht ein Server `kind`
  (`agentkit` mit `["mcp-serve", "--demo", "--no-mcp"]`, siehe Falle
  „MCP-Rekursion“) und ein Server `weg` mit einem Pfad, den es nicht gibt. `kind`
  ist verbunden, `weg` nicht (`os error 2` oder `3`), und der neue Versuch meldet
  die restlichen Versuche. Ohne `--mcp-config` zeigt `/mcp` die Server aus
  `~/.agentkit/.mcp.json`.
- **MCP-Selbststart (#484):** in einem Wegwerf-`AGENTKIT_HOME` ein Eintrag
  `agentkit` mit `["mcp-serve", "--demo"]`, also ohne `--no-mcp`, dann `/mcp` im
  REPL. Der Server ist verbunden, die Prozesszahl wächst nicht weiter, und nach
  `/exit` ist keiner übrig. `agentkit_app/tests/mcp_self_start.rs` prüft dasselbe
  in der CI; von Hand nur, wenn sich dort etwas geändert hat.
- **„program not found“** bei einem Server, der nur mit Namen eingetragen ist,
  heißt: der Starter liegt nicht im `PATH` dieser Shell. Die
  Shell des Tests kann einen anderen `PATH` haben als das Terminal des Nutzers;
  vor einem Befund dort gegenprüfen. „Verbindung geschlossen“ bei einem
  `npx`-Server heißt meist, dass `npx` sein `node` nicht findet.
- **Skills über MCP:** `mcp-serve --demo --no-mcp --expose-skills --skills
  agentkit_app/skills`, auf stdin je eine Zeile JSON-RPC 2.0 mit `id`:
  `initialize`, `resources/list` und `prompts/list`. Beide Listen nennen die
  Skills. Ohne `--expose-skills` kommt `-32601`.
- **Installation per Name** (nur nach einem stabilen Tag): in einem
  Wegwerf-`AGENTKIT_HOME` `agentkit skills install diff-review` und `agentkit
  plugins install dokumente`; beide müssen aus dem Release laden. Der
  Download wird gegen `SHA256SUMS` geprüft.
- **ACP über TCP:** `acp --listen 127.0.0.1:PORT -w DIR` mit
  `AGENTKIT_ACP_TOKEN`, dann über `acp --connect` ein `initialize` und
  `session/new` schicken. Ein falsches Token muss mit Exit 2 enden. Mit
  `--demo` am Server läuft auch `session/prompt` bis `stopReason`.

### Mit echtem Modell

Arbeitsverzeichnis im Scratchpad anlegen, nie im Repo. Als Testdokument dient
ein PDF mit Gliederung und mindestens 50 Seiten; die Beispiele unten nennen es
`tvl.pdf` (ein Tarifvertrag), für den Vergleich zweier Dokumente dazu eine
zweite Fassung. Vor dem Test bereitlegen lassen: Eine Agentensitzung darf oft
nichts herunterladen.

Die Modell-Tests brauchen Skills und Plugin im echten `~/.agentkit`, weil
`pakete-pruefen.sh` nur in sein Wegwerf-Verzeichnis installiert:

```
agentkit skills install <agentkit-skills.json>
agentkit plugins install <agentkit-plugins.json>
```

Beides bleibt danach installiert und wirkt in jedem Lauf des Nutzers. Das
gehört in den Bericht (Abschnitt 6, „Eigener Zustand“).

| Prüfung | Aufruf | Erwartet |
|---|---|---|
| Plugin „dokumente“ | `agentkit run dokumente -y --no-graph "Wie lange dauert die Probezeit nach tvl.pdf …"` | sechs Monate, § 2 Abs. 4, mit Fundstelle; Spur zeigt `doc_ingest`, dann `grep`/`read_file` auf Abschnitten |
| `doc_ingest` wiederholt | dieselbe Datei noch einmal | „bereits zerlegt und unverändert“ |
| `doc_ingest` nach Änderung | Quelle ergänzen, noch einmal | „hat sich geändert“, neuer Abschnitt vorhanden, eigene Datei im Bundle bleibt |
| `doc_ingest` absoluter Pfad | dieselbe Datei absolut | gilt als dieselbe Quelle |
| `doc_ingest` fremdes Verzeichnis | Zielordner mit fremdem Inhalt | `ERROR`, nichts gelöscht |
| Skills mitladen | „Welche Skills stehen dir zur Verfügung?“ | alle installierten; mit `--tools none` keine; über `agentkit run dokumente` nur die zwei des Plugins |
| `--skills DIR` | eigenes Verzeichnis | dessen Skill erscheint |
| Skill in Benutzung | `diff-review` auf einem Repo mit eingebautem Fehler | der Fehler wird genannt |
| Denktiefe | `--reasoning-effort low`, dann ein ungültiger Wert | Antwort; dann klare Meldung und Exit 2 |
| ACP-Prompt | `agentkit run dokumente acp --listen …`, `session/prompt` über die Brücke | Antworttext und Abschluss mit `stopReason` |
| Bild | `--image bild.png "Was ist zu sehen?"` mit einem Modell, das Bilder versteht | Antwort beschreibt das Bild |
| `web_fetch` | nach einer öffentlichen Seite fragen, ohne und mit `AGENTKIT_WEB_FETCH=1 … -y`; dann nach `http://127.0.0.1/` | ohne Schalter fehlt das Werkzeug; mit Schalter Text der Seite; lokale Adresse abgelehnt |
| `.gitignore` | in einem Git-Repo mit `grep` nach einem Wort suchen lassen, das auch in einer ignorierten Datei steht | ignorierte Datei fehlt; mit `include_ignored` erscheint sie |
| `AGENTS.md` im Unterordner | Datei in einem Unterordner bearbeiten lassen, dessen `AGENTS.md` eine auffällige Regel enthält | die Regel wird befolgt |
| Eigener Befehl | `~/.agentkit/commands/NAME.md` anlegen, im REPL `/NAME text` | Prompt läuft, `$ARGUMENTS` ist ersetzt |
| `/undo` über Sitzungen | Wegwerf-Home mit `"persist_undo": true`; im REPL mit `--session FILE` eine Datei ändern lassen, neu starten, `/undo`; noch einmal ändern, `checkpoints purge` | alter Inhalt zurück; `purge` leert `AGENTKIT_HOME/checkpoints` für den Workspace. Einmal-Aufrufe legen nichts ab |
| `--sandbox` (Linux/WSL) | `run_shell` soll außerhalb des Workspace schreiben | Schreiben scheitert, im Workspace gelingt es |
| `--sandbox-no-tcp` (Linux ab 6.7/WSL) | `run_shell` soll einen lokalen TCP-Port erreichen; Gegenprobe nur mit `--sandbox` | „Permission denied“; die Gegenprobe verbindet. Anderswo Exit 3 beim Start |
| `work` | Projekt mit `--items` anlegen, `work run`; aus einem zweiten Terminal `pause`; ein offenes Item mit `edit-item` ändern, eines mit `delete-item` löschen (während des Laufs hält er die Projektsperre); dann `resume` | Lauf hält an und setzt fort; der neue Text gilt, das gelöschte Item läuft nicht |

Fundstellen nachprüfen: Die zitierte Stelle in den Abschnittsdateien unter
`.agentkit/docs/<name>/` suchen. Eine nicht nachgeprüfte Seitenzahl im Bericht
als solche kennzeichnen.

## 6. Fallen beim Testen

- **stdin:** Jeder nicht interaktive Aufruf braucht `</dev/null`, sonst liest
  agentkit stdin bis EOF und hängt.
- **Exit-Code:** direkt nach dem Aufruf sichern. Ein `echo` oder eine Pipe
  dazwischen überschreibt ihn (`${PIPESTATUS[0]}` verwenden). Exit 101
  (Windows) oder 141 (Linux) hinter `| head` ist kein Befund: `head` hat die
  Pipe geschlossen. Exit 101 ohne Pipe ist ein Absturz. In eine Datei
  schreiben und die kürzen.
- **MCP-Rekursion:** Seit #484 startet ein `agentkit mcp-serve`, das in der
  `.mcp.json` des eigenen `AGENTKIT_HOME` steht, höchstens eine Kopie; die meldet
  ihren eigenen Eintrag als nicht verbunden. Eine schnell wachsende Prozesszahl
  ist damit ein Fehler des Kandidaten. Bei Binaries bis v0.34.0-rc.3 und hinter
  einem Starter, der die Umgebung nicht weitergibt (Container), gehört weiterhin
  `--no-mcp` in den Eintrag.
  Eindämmen: die Test-Exe umbenennen, dann die eigenen Prozesse per PID beenden.
- **Echte Konsole:** TUI und `graph doctor --repair` brauchen eine; ohne sie
  wartet die TUI endlos. Unter Linux hilft `script -qfec`, unter Windows eine
  eigene Konsole mit `WriteConsoleInput`. Enter mindestens 1 s nach dem Text
  schicken, sonst gilt beides als eingefügter Text. Ctrl+D beendet nur bei
  leerem Eingabefeld. Ein geschicktes Tastenereignis Ctrl+C löst dort kein Signal
  aus; dafür braucht es `GenerateConsoleCtrlEvent`.
- **WSL aus Git Bash:** `MSYS_NO_PATHCONV=1 wsl.exe -d <distro> -e bash <skript>`.
  Ohne die Variable wird der Pfad umgeschrieben, ohne `-e` ersetzt eine zweite
  Shell die Variablen vorab.
- **Stdout und Stderr trennen:** Die Antwort steht auf stdout, die Werkzeugspur
  auf stderr. Beide in eigene Dateien schreiben, sonst geht bei einem Fehler
  die Ursache verloren.
- **„latest“ ist der letzte stabile Release.** `agentkit skills install NAME`
  ohne Pfad lädt bei einem Kandidaten die Pakete des letzten stabilen
  Releases, nicht die des Kandidaten. Ein Erfolg dort sagt nichts über den
  Kandidaten; dessen Pakete per Pfad installieren.
- **Kosten im Blick behalten:** Tokenzahl am Ende der Spur notieren. Startet
  eine einfache Frage Sub-Agenten, ist das ein Befund.
- **Eigener Zustand:** Was der Test in `~/.agentkit` hinterlässt (installierte
  Skills und Plugins), im Bericht nennen. Testserver am Ende beenden.

## 7. Bericht

Zuerst das Urteil in einem Satz: Kann der Kandidat raus, ja oder nein. Dann:

1. Tabelle der Prüfungen mit Ergebnis.
2. Auffälligkeiten, getrennt nach „Fehler des Kandidaten“ und „Umgebung“.
3. Nicht getestet, mit Grund.
4. Zustand auf dem Rechner.
5. Der nächste Schritt als Empfehlung.

## Pflege

Nach jedem Durchlauf, bevor die Sitzung endet:

- **Neues Feature im Kandidaten:** eine Zeile in den Sockel (Abschnitt 5), und
  wo es ohne Modell geht, eine `erwarte`-Zeile in `pakete-pruefen.sh` oder ein
  eigenes Skript daneben.
- **Neue Falle:** in Abschnitt 6, mit dem Kennzeichen, an dem man sie erkennt.
- **Überholtes:** streichen. Der datierte Netz-Stand in Abschnitt 4 gilt nur,
  solange er sich nachmessen lässt.
- **Offene Lücken** des letzten Durchlaufs (v0.34.0-rc.4) stehen hier, bis sie
  geschlossen sind:
  - die Binaries für macOS und Linux aarch64: nur die Smoke-Tests des
    Release-Workflows laufen dort
  - Linux auf einem Rechner ohne WSL
  - TUI mit dem Auge eines Menschen (Größe ändern, Scrollen, Farben); Freigabe-Karte,
    Korrektur mit F4, Warteschlange und Esc sind per Skript belegt
  - Ausweichmodell (`*_FALLBACK_MODELS`) beim echten Anbieter; mit einem lokalen
    Stub, der HTTP 429 liefert, ist es belegt
  - der Download-Weg des Setup-Skripts; `-FromSource` und der Abbruch bei laufender
    Exe sind belegt
  - `web_fetch` mit echtem Modell über ACP
