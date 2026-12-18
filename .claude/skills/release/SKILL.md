---
name: release
description: Einen agentkit-Release veröffentlichen — Release-Kandidat (vX.Y.Z-rc.N) oder stabilen Release (vX.Y.Z). Version setzen, Commit und Tag auf main, Release-Workflow abwarten, Release und Assets prüfen, danach rc-test anstoßen. Verwenden, wenn ein RC oder Release gebaut, getaggt oder veröffentlicht werden soll.
---

# Release veröffentlichen

Ein Tag ist öffentlich und bleibt. Der Ablauf macht deshalb vor dem Tag alles
prüfbar und danach nichts mehr rückgängig. Getestet wird ein Kandidat mit dem
Skill `rc-test`; dieser Skill bringt ihn dorthin und macht aus einem
bestandenen Kandidaten den stabilen Release.

## 1. Vorher klären

Taggen und Pushen nur auf ausdrücklichen Auftrag. Vor dem ersten Schreibschritt
diese Punkte dem Nutzer nennen und bestätigen lassen:

- **Kandidat oder stabil, und welche Nummer.** Letzte Tags:
  `git tag --sort=-creatordate | head -5`. Der nächste Kandidat zählt `rc.N`
  hoch; eine neue Minor-Version beginnt mit `rc.1`. „Einen Release bauen“
  meint meist den stabilen Tag; im Zweifel fragen.
- **Was hinein soll.** `gh pr list` zeigt offene PRs; für jeden entscheiden
  lassen, ob er vorher gemergt wird. Was seit dem letzten Tag neu ist:
  `git log --oneline --merges <letzter-tag>..origin/main`.
- **Stabil nur nach bestandenem Kandidaten.** Der stabile Tag kommt auf den
  Stand eines Kandidaten, der mit `rc-test` „kann raus“ bekommen hat.
  `git diff <letzter-rc> origin/main -- . ':!website' ':!.claude'` muss leer
  sein, bevor die Version gesetzt wird. Ist er es nicht, erst einen neuen
  Kandidaten.

Dann den Zustand prüfen:

```
git fetch origin --tags
git switch main && git merge --ff-only origin/main
git branch --show-current                   # main
git status --short                          # leer
git rev-parse HEAD origin/main              # zweimal derselbe Commit
git tag -l vX.Y.Z-rc.N; git ls-remote --tags origin vX.Y.Z-rc.N   # beide leer
gh run list --workflow ci.yml --commit "$(git rev-parse HEAD)"
```

Der CI-Lauf für genau diesen Commit muss grün sein. Ein roter, laufender oder
fehlender Lauf ist kein Stand für einen Tag.

## 2. Version setzen

```
bash .claude/skills/release/version-setzen.sh X.Y.Z-rc.N   # oder X.Y.Z
```

Das Skript ändert die Version in `agentkit_app/Cargo.toml`,
`agent_framework_rs/Cargo.toml` und den sechs Lockfiles (`agentkit_app`,
`agent_framework_rs`, `agentkit_graph`, `agentkit_swarm`, `agentkit_viz`,
`agentkit_work`). Es bricht ab, wenn nicht genau neun Zeilen in acht Dateien
wechseln oder ein Lockfile nicht mehr zu seinem Manifest passt. Es committet
nichts.

Unter Windows meldet git danach „LF will be replaced by CRLF“; das ist der
Checkout, `git diff --stat` muss trotzdem 8 Dateien und 9 Zeilen zeigen.

## 3. Commit, Push, Tag

Der Release-Commit geht ohne PR direkt auf `main`; er enthält nur die acht
Dateien. Commit und Tag mit derselben Identität wie die übrigen Commits des
Auftraggebers (siehe `CLAUDE.md`). Jeder Schritt nur, wenn der vorige gelang:

```
git commit -m "release: vX.Y.Z-rc.N" -- agentkit_app/Cargo.toml agent_framework_rs/Cargo.toml '*/Cargo.lock' \
  && git push origin main \
  && git tag -a vX.Y.Z-rc.N -m "release: vX.Y.Z-rc.N" \
  && git push origin vX.Y.Z-rc.N
```

- Erst `main`, dann den Tag. Der Push auf `main` startet `ci.yml`; `pages.yml`
  läuft nur bei Änderungen unter `website/`.
- Wird der Push auf `main` abgewiesen (inzwischen weitergezogen): nicht
  rebasen und erneut pushen, sondern den lokalen Release-Commit verwerfen und
  zurück zu Abschnitt 1, denn der Inhalt des Releases hat sich geändert.
- Kann aus der Umgebung kein Tag gepusht werden: Release-Workflow per Hand
  starten, `gh workflow run release.yml -f tag=vX.Y.Z-rc.N --ref main`. Die
  Action legt den Tag auf den Commit, auf dem `main` beim Start steht.
  Unmittelbar davor `git ls-remote origin refs/heads/main` gegen den
  Release-Commit prüfen, danach `git ls-remote --tags origin vX.Y.Z-rc.N`:
  der Tag muss auf den Release-Commit zeigen. Zwischen beiden kann ein
  fremder Merge landen; dann ist der Release falsch und der Nutzer
  entscheidet. Existiert der Tag schon, legt der Workflow keinen Release an,
  obwohl er grün endet.

## 4. Build abwarten

Der Tag startet `.github/workflows/release.yml`:

```
gh run list --workflow release.yml --branch vX.Y.Z-rc.N
gh run watch <id> --exit-status
```

Bei einem Tag-Push heißt der Lauf nach dem Tag (`--branch`). Nach einem
Dispatch stattdessen `--event workflow_dispatch` und den Commit prüfen.

Im Hintergrund warten, nicht in einer Schleife abfragen. Erwartet sind acht
grüne Jobs: `build voll` und `build cli` je für Linux und Windows,
`ctxman_rs (Tests + Paket)`, `agentkit_swarm (Tests)`, `agentkit_work (Tests)`
und `GitHub Release`.

Schlägt ein Job fehl, bleibt der Tag stehen. Kein Tag wird verschoben oder
gelöscht ohne ausdrücklichen Auftrag. Die Ursache per PR beheben, dann den
nächsten Kandidaten taggen.

## 5. Release prüfen

```
gh release view vX.Y.Z-rc.N --json isPrerelease,assets,body
```

- **Acht Assets:** `agentkit-linux-x86_64`, `agentkit-windows-x86_64.exe`,
  `agentkit-cli-linux-x86_64`, `agentkit-cli-windows-x86_64.exe`,
  `agentkit-examples.zip`, `agentkit-skills.json`, `agentkit-plugins.json`,
  `ctxman-<version>.crate`.
- **Pre-Release:** ein Kandidat muss `isPrerelease: true` sein, ein stabiler
  Release `false`. Nur der stabile wird `latest`, und von dort installieren
  `agentkit skills install NAME`, `plugins install NAME` und das Setup-Skript.
- **Release-Notes:** GitHub erzeugt sie aus den gemergten PRs. Prüfen, dass
  die erwarteten PRs darin stehen. Den Text nur auf Wunsch ändern.

## 6. Danach

- **Kandidat:** Skill `rc-test` mit diesem Tag. Erst sein Urteil entscheidet
  über den stabilen Release.
- **Stabil:** Die Website nennt den neuen Stand nicht von selbst. Ein
  Website-PR („Stand von vX.Y.Z“) braucht einen eigenen Auftrag, weil `main`
  die Website sofort veröffentlicht (Skill `pr-abschluss`). Den Skill `rc-test`
  nach dem Durchlauf nachziehen, wie er es selbst verlangt.

## 7. Bericht

1. Tag, Commit und Link zum Release.
2. Workflow-Lauf mit Ergebnis der acht Jobs.
3. Assets und Pre-Release-Status, wie beobachtet.
4. Was nicht geprüft wurde, mit Grund.
5. Nächster Schritt: `rc-test` für einen Kandidaten, Website-PR für einen
   stabilen Release.

## Pflege

Nach jedem Release, bevor die Sitzung endet:

- Ändert sich `release.yml` (Jobs, Assets, Auslöser), Abschnitt 4 und 5 und
  die erwarteten Zahlen hier nachziehen.
- Kommt ein Crate mit eigener Version oder eigenem Lockfile dazu, Liste und
  erwartete Zahlen in `version-setzen.sh` anpassen.
- Neue Falle: in den Abschnitt, in dem sie auftrat, mit dem Kennzeichen, an
  dem man sie erkennt.
