# Installing agentkit (Windows, Linux, macOS)

`agentkit` lässt sich als **Executable auf dem Rechner installieren** — als nativer
**Rust**-Build (One-shot, REPL und — mit Feature `tui` — ein interaktives
Terminal-UI).

> Without an API key, agentkit runs in a built-in offline **demo mode** at the terminal, so
> the executable is usable right after the installation. A headless run (`-p`, a pipe,
> `--format json`, …) needs `--demo` for that; without a provider it ends with exit 3. For a
> real model set `OPENAI_API_KEY` (optionally `OPENAI_MODEL`), `ANTHROPIC_API_KEY`
> (optionally `ANTHROPIC_MODEL`) or the `AZURE_OPENAI_*` variables.

```bash
agentkit "Was ist 17 + 25?"     # One-shot: Auftrag ausführen, Antwort streamen
agentkit --repl                 # interaktiver Zeilen-REPL (Gedächtnis bleibt erhalten)
agentkit --tui                  # Terminal-UI (nur Rust-Build mit Feature `tui`)
agentkit --demo "3 + 4"         # Demo-Modus erzwingen (kein Netz/Key nötig)
agentkit --help
```

---

## Fastest way (Windows): one command

No Rust, no clone, no admin. The setup script downloads the prebuilt executable from the
GitHub release, puts it into `%LOCALAPPDATA%\Programs\agentkit\bin`, adds that directory
to the **user PATH** and creates the configuration at
`%USERPROFILE%\.agentkit\config.json`:

```powershell
irm https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1 | iex
```

Then only **enter the Azure values** (see [configuration](#konfiguration-agentkitconfigjson)):

```powershell
notepad $env:USERPROFILE\.agentkit\config.json
agentkit config show            # checks that everything is set
agentkit "What is 17 + 25?"     # open a new shell so the PATH takes effect
```

With options: `iex` passes no parameters, so use a script block:

```powershell
$s = 'https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1'
& ([scriptblock]::Create((irm $s))) -NoTui            # slim variant without terminal UI
& ([scriptblock]::Create((irm $s))) -Version v0.11.0  # specific version
& ([scriptblock]::Create((irm $s))) -FromSource       # build locally from source (needs Rust)
& ([scriptblock]::Create((irm $s))) -Uninstall        # remove executable + PATH entry
```

| Option | Effect |
|---|---|
| `-NoTui` | slim variant **without terminal UI**, for scripts/pipelines/CI (see [variants](#fertige-binaries-herunterladen-ci-releases)) |
| `-Version v0.11.0` | specific release tag (default: `latest`) |
| `-WithExamples` | unpack the examples (accounts_payable, pr_review incl. ADO reviewer script, coding_swarm, ...) from the release into `<InstallDir>\examples` (from v0.13.0) |
| `-InstallDir DIR` | other target directory (default: `%LOCALAPPDATA%\Programs\agentkit`) |
| `-NoPath` | leave PATH untouched |
| `-NoCompletions` | do not append PowerShell completions to `$PROFILE` |
| `-FromSource` | build locally with `cargo` instead of downloading (respects `-NoTui`) |
| `-Uninstall` | remove executable, examples and PATH entry (the configuration and other files in `<InstallDir>` stay, and so does the PATH entry if other files are left in `bin`); with the same `-InstallDir` as for the installation |

> Exactly one thing is changed permanently: the **user PATH variable**, which is what
> "add to PATH" means on Windows. No admin, no installer, no uninstall entries;
> `-Uninstall` removes it again.

---

## Aus dem Quellcode bauen: Install-Skript

Die Skripte bauen lokal (via `cargo install`) und legen `agentkit` in den PATH.

**Linux / macOS**

```bash
./scripts/install.sh            # mit Terminal-UI + PDF
./scripts/install.sh --no-tui   # ohne Terminal-UI (schlanker)
```

**Windows (PowerShell)**

```powershell
.\scripts\install.ps1
.\scripts\install.ps1 -NoTui
```

> Die Skripte richten zusätzlich die **Shell-Completion** ein
> (bash/fish unter Linux/macOS in die XDG-User-Verzeichnisse, PowerShell wird an
> `$PROFILE` angehängt). Manuell geht das jederzeit über
> `agentkit completions <bash|zsh|fish|powershell>` — siehe
> [`agent_framework_rs/README.md`](agent_framework_rs/README.md#shell-completions).

---

## Aus dem Quellcode bauen: cargo install

Voraussetzung: [Rust/Cargo](https://rustup.rs). Ergebnis ist eine schlanke, schnelle
Executable ohne Laufzeitabhängigkeiten.

```bash
# Installiert `agentkit` nach ~/.cargo/bin — derselbe Feature-Satz wie der Release
cargo install --path agentkit_app --bin agentkit --features "tui pdf ctxman tiktoken graph work viz sandbox"

# Ohne Terminal-UI (schlanker), sonst identisch
cargo install --path agentkit_app --bin agentkit --features "pdf ctxman tiktoken graph work viz sandbox"
```

> Das sind exakt die Feature-Sätze der beiden Release-Varianten (siehe Tabelle unten);
> `scripts/install.ps1` bzw. `scripts/install.sh` bauen mit genau denselben.
> `pdf` bringt das `read-pdf`-Kommando und das `read_pdf`-Tool (z. B. für den
> [Accounts-Payable-Demo](agent_framework_rs/examples/accounts_payable/README.md)),
> `tiktoken` die exakte Token-Zählung für `ctxman`.

Stelle sicher, dass `~/.cargo/bin` (Windows: `%USERPROFILE%\.cargo\bin`) im PATH liegt —
`rustup` richtet das normalerweise ein.

---

## Fertige Binaries herunterladen (CI-Releases)

On every version tag (`v*`) the workflow
[`.github/workflows/release.yml`](.github/workflows/release.yml) builds the **Rust**
executables for Linux (x86_64, aarch64, plus a static x86_64 build against musl), Windows
(x86_64) and macOS (Intel x86_64, Apple Silicon aarch64) and attaches them to the GitHub
release:

```bash
git tag v0.11.0
git push origin v0.11.0
```

Each platform has **two variants**: the same agent core, only a different feature set:

| File | Platform | Features | Use |
|---|---|---|---|
| `agentkit-windows-x86_64.exe`     | Windows | `tui pdf ctxman tiktoken graph work viz sandbox` | interactive daily use (incl. `agentkit --tui`) |
| `agentkit-linux-x86_64`           | Linux   | `tui pdf ctxman tiktoken graph work viz sandbox` | same |
| `agentkit-cli-windows-x86_64.exe` | Windows | `pdf ctxman tiktoken graph work viz sandbox` | **scripts, pipelines, CI** — without `ratatui`, smaller |
| `agentkit-cli-linux-x86_64`       | Linux   | `pdf ctxman tiktoken graph work viz sandbox` | same |
| `agentkit-linux-aarch64`          | Linux aarch64 (arm64) | `tui pdf ctxman tiktoken graph work viz sandbox` | interactive daily use |
| `agentkit-cli-linux-aarch64`      | Linux aarch64 (arm64) | `pdf ctxman tiktoken graph work viz sandbox` | scripts, pipelines, CI |
| `agentkit-macos-x86_64`           | macOS Intel | `tui pdf ctxman tiktoken graph work viz sandbox` | interactive daily use |
| `agentkit-cli-macos-x86_64`       | macOS Intel | `pdf ctxman tiktoken graph work viz sandbox` | scripts, pipelines, CI |
| `agentkit-macos-aarch64`          | macOS Apple Silicon | `tui pdf ctxman tiktoken graph work viz sandbox` | interactive daily use |
| `agentkit-cli-macos-aarch64`      | macOS Apple Silicon | `pdf ctxman tiktoken graph work viz sandbox` | scripts, pipelines, CI |
| `agentkit-linux-x86_64-musl`      | Linux x86_64, static (musl) | `tui pdf ctxman tiktoken graph work viz sandbox` | systems without glibc, e.g. Alpine |
| `agentkit-cli-linux-x86_64-musl`  | Linux x86_64, static (musl) | `pdf ctxman tiktoken graph work viz sandbox` | containers without glibc, e.g. Alpine |

Without a platform in the table, the file is for x86_64. The `sandbox` feature (Landlock)
only works on Linux; on Windows and macOS a requested `--sandbox` fails at start.

The other Linux binaries are linked against glibc and do not start on systems without it,
such as Alpine containers. For those, take the `-musl` file: it is statically linked, needs
no C library on the system and runs on any x86_64 Linux, glibc or not. On Alpine, for
example, with BusyBox `wget` and `sha256sum` (no `curl` needed):

```sh
asset=agentkit-cli-linux-x86_64-musl
base=https://github.com/rudi77/agentkit_rs/releases/latest/download
wget -q "$base/$asset" && wget -q "$base/SHA256SUMS" &&
  grep -E "[ *]$asset\$" SHA256SUMS > "$asset.sha256" &&
  sha256sum -c "$asset.sha256" &&
  chmod +x "$asset" && mv "$asset" /usr/local/bin/agentkit
```

The chain stops at the first failing step: a download without a line in `SHA256SUMS` or
with a wrong checksum is never made executable or installed.

The GitHub Action (`action.yml`) keeps the glibc file for Linux runners.

Current releases include a `SHA256SUMS` file with the SHA-256 of each asset. The setup
script (`scripts/agentkit_setup.ps1`) and the GitHub Action (`action.yml`) abort on a
mismatch and warn if the file is absent. `agentkit --upgrade` and downloads through
`agentkit skills install` or `agentkit plugins install` require the file.
To check a manual download, run `sha256sum -c --ignore-missing SHA256SUMS`. For
reproducible installs, pin a release tag (`-Version <tag>`, Action input `version`).
The checksum detects corruption in transit. Anyone who can replace both the asset
and its checksum in the release can defeat this check.

The setup script itself is a release asset (`agentkit_setup.ps1`) and listed in
`SHA256SUMS`. To check it before running it, download both files into one directory and
check exactly the script's line; both commands fail when the line is missing:

```bash
grep -E '[ *]agentkit_setup[.]ps1$' SHA256SUMS | sha256sum -c -
```

```powershell
$line = Select-String -Path SHA256SUMS -Pattern '[ *]agentkit_setup[.]ps1$'
if (-not $line) { throw 'SHA256SUMS has no entry for agentkit_setup.ps1' }
if ((Get-FileHash -Algorithm SHA256 agentkit_setup.ps1).Hash -ne $line.Line.Split(' ')[0]) { throw 'checksum mismatch' }
```

To [verify the origin of the script](#verify-build-provenance), check the downloaded
file before starting the local copy (`.\agentkit_setup.ps1`).

Seit v0.13.1 enthalten alle Varianten das volle **Context-Management** (`ctxman`):
Watermark-GC, verlustfreie Auslagerung großer Tool-Ergebnisse (`expand_context_ref`)
und Snapshot-Resume über Prozessgrenzen. Es ist ohne Flag an: mit einer Sitzung liegt
sein Zustand in `~/.agentkit/ctx/<projekt>/<sitzung>` und wird mit ihr fortgesetzt
(`--continue`), ohne Sitzung lebt er nur für den Lauf. `--ctx <dir>` wählt einen
anderen Ort, `--no-ctx` schaltet es für einen Lauf ab, `"ctx": false` in
`config.json` dauerhaft; mit `--tools` ist es ebenfalls aus.

Ebenso in allen Varianten: der **Wissensgraph** (`graph`). Er ist ohne Flag an
(Projekt-Bundle in `<workspace>/.agentkit/graph`, angelegt beim ersten Merken;
`--graph <dir>` wählt einen anderen Ort, `--no-graph` schaltet ihn für einen Lauf ab,
`"graph": false` in `config.json` dauerhaft) und
gibt dem Agenten ein Gedächtnis über Sessions hinweg — `graph_search`,
`graph_remember`, `graph_promote`, `graph_retract` und Provenance zu jeder
gespeicherten Aussage. Dauerhaft wird nur, was mit einem wörtlichen Zitat aus
einem Tool-Ergebnis belegt ist. `--graph-readonly` lässt ihn nur lesen und fasst
das Verzeichnis nicht an. Mehrere `agentkit`-Prozesse dürfen denselben Graphen
gleichzeitig benutzen. Projektübergreifendes Wissen liegt in `~/.agentkit/graph`
und wird in jedem Projekt mitgelesen (IDs mit `u:`); dorthin hebt nur der Mensch
etwas: `agentkit graph promote --user <ID>`. `agentkit graph status|list|show|forget|
merge|rename|doctor|trust` zeigt und pflegt den Bestand. Mit `--consolidate` (oder
`"graph_consolidate": true`) bildet am Sitzungsende ein zusätzlicher Modellaufruf
Aussagen aus dem Verlauf. Dynamisch erzeugte Schwarm-Mitglieder
teilen sich denselben Graphen.

Und ebenfalls in allen Varianten: die **Arbeits-Runtime** (`work`). `agentkit work
create --title … --objective …` legt ein Vorhaben an, `agentkit work run <id>`
arbeitet es ab, `agentkit work status <id>` zeigt den Stand, `agentkit work resume
<id>` macht nach einem Absturz oder Ctrl-C dort weiter, wo es stand. Gedacht für
Vorhaben, die länger laufen als ein einzelner Agent-Lauf: der Arbeitszustand liegt
in einem Journal unter `.agentkit/work/<projekt-id>/`, nicht im Prozess.

There is no daemon: to run work on a schedule, let cron, a systemd timer or the
Windows Task Scheduler start `agentkit work run <id> -y`. Recipes, overlap protection
and exit codes are in
[agentkit_work/README.md](agentkit_work/README.md#running-on-a-schedule).

Und seit v0.20.0 ebenfalls überall dabei: der **Betrachter** (`viz`). `agentkit
--trace DIR` schreibt den Ereignisstrom eines Laufs als NDJSON mit, `agentkit viz`
zeigt ihn im Browser — Agenten, Verlauf, Kontext, Zeitleiste, Schwarm-Verkehr,
Graph und Work-Zustand, live während des Laufs oder nachträglich aus der Datei:

```bash
agentkit --trace .agentkit/trace "Analysiere dieses Crate"   # Terminal 1
agentkit viz --graph .agentkit/graph                          # Terminal 2
```

Ohne `--trace` nimmt er den Standardort im Arbeitsverzeichnis; `--work`, `--graph`
und `--port` zeigen ihn woandershin. Er liest ausschließlich, bindet sich nur an
`127.0.0.1` und verlangt ein beim Start erzeugtes Zufalls-Token. Ein Trace enthält
alles, was der Agent gelesen und geschrieben hat — entsprechend behandeln.

The `cli` variant behaves the same: one-shot, REPL, `--format json`, exit codes,
`read-pdf`, skills, MCP, sub-agents. It only has no terminal UI; `--tui` is refused there
with a message on stderr and exit code 1. For automation this is the right choice: a
smaller binary and nothing that could start a UI. `pdf` is in **both** on purpose:
especially in pipelines, `agentkit read-pdf` is the deterministic, token-free tool (see the
[accounts payable demo](agent_framework_rs/examples/accounts_payable/README.md)).

Download, make executable (`chmod +x` on Linux and macOS) and put it into a directory on
PATH, or on Windows simply use the [setup script](#fastest-way-windows-one-command)
(`-NoTui` picks the slim variant). On macOS, for example (`uname -m` picks Intel
`x86_64` or Apple Silicon `aarch64`; the file keeps its asset name until the checksum
check has passed):

```bash
asset="agentkit-macos-$(uname -m | sed 's/^arm64$/aarch64/')"
base=https://github.com/rudi77/agentkit_rs/releases/latest/download
curl -fsSL --fail-early -O "$base/$asset" -O "$base/SHA256SUMS" &&
  grep -E "[ *]$asset\$" SHA256SUMS | shasum -a 256 -c &&
  chmod +x "$asset" &&
  mv "$asset" ~/.local/bin/agentkit   # any directory on PATH
```

The chain stops at the first failing step, so a file with a wrong checksum is not installed.

The macOS binaries are not signed with a developer certificate and not notarized. A
download with `curl` runs directly; a file downloaded in a browser carries the quarantine
flag, and Gatekeeper blocks it until you remove the flag:
`xattr -d com.apple.quarantine agentkit`.

Zusätzlich liegt ab v0.13.0 **`agentkit-examples.zip`** im Release: die kompletten
Beispiele (accounts_payable, `pr_review` inkl. ADO-Reviewer-Skript, coding_swarm,
logwatch, win_triage, dokumente) zum Entpacken neben die Binary — unter Windows per
`-WithExamples` des Setup-Skripts, unter Linux:

```bash
curl -fsSL -o /tmp/agentkit-examples.zip \
  https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit-examples.zip
unzip /tmp/agentkit-examples.zip -d ~/agentkit   # -> ~/agentkit/examples/…
```

### Verify build provenance

Someone who can replace a release asset could also replace its checksum. The
[release workflow](.github/workflows/release.yml) publishes a signed build
attestation to GitHub before uploading the files. It links the digest of each
asset, including `SHA256SUMS`, to the workflow and source commit. GitHub stores
the attestation separately from the release downloads.

Use an authenticated [GitHub CLI](https://cli.github.com/manual/gh_attestation_verify)
in the download directory. Replace `agentkit-linux-x86_64` with the file you
downloaded, for example `agentkit_setup.ps1`. Run this before executing the file.

```sh
gh attestation verify agentkit-linux-x86_64 --repo rudi77/agentkit_rs --signer-workflow rudi77/agentkit_rs/.github/workflows/release.yml
```

Success means the release workflow attested these exact bytes. To check the
source commit, add `--source-digest <commit>` with the full SHA you trust.
For a build triggered by a tag push, also add `--source-ref refs/tags/<tag>`
to check the tag that triggered the build.

A manual run on a branch records the branch as its source ref. The workflow
creates the release tag later. Two manual releases from the same commit can
both pass the commit check even when their `agentkit-examples.zip` archives
contain different tags in `examples/VERSION`. A valid attestation still relies
on the integrity of the source and build workflow.

If verification fails, stop before installing. Older releases may have no
attestation. This check is manual. The setup script, GitHub Action and
`agentkit --upgrade` keep their checksum checks and do not verify attestations.

---

## Aktualisieren

```bash
agentkit --upgrade            # neueste Release-Version installieren
agentkit --upgrade vX.Y.Z     # genau diese Version (auch Downgrade); "v" ist optional;
                              # nur Releases mit SHA256SUMS (siehe Hinweis unten)
```

Downloads the matching release asset (see the table above) from GitHub and replaces the
running binary. It works on every platform in the table above (Linux x86_64/aarch64,
Windows x86_64, macOS x86_64/aarch64); on any other platform `--upgrade` refuses with a
hint to `cargo install --path agentkit_app --bin agentkit --features "..."` (build from
source). A static musl build stays on the `-musl` file of its variant; a musl build on a
platform without such a file (anything but Linux x86_64) refuses the same way. Older
releases have no `-musl` files, so `--upgrade` from a musl build to such a version fails
with a download error. Releases up to v0.34.0-rc.3 have no macOS or aarch64 assets, so on those
platforms `--upgrade` to such a version fails with a download error. If the installed
binary lives in a directory the current user does not own (e.g. a root-owned system
install), `--upgrade` needs elevated rights (`sudo`/admin shell).

> `--upgrade` checks the download against the release's `SHA256SUMS` before it runs or
> installs it, and it is strict: a release without that file, without an entry for the
> asset, with a malformed entry or with a different hash is not installed, and the running
> binary stays unchanged. Releases from before `SHA256SUMS` existed therefore cannot be
> installed with `--upgrade`; use the setup script or a manual download for them. Like the
> setup script, this guards against a corrupted or tampered download, not against a
> compromised release.

<a id="skills-und-plugins-nachinstallieren"></a>

## Installing skills and plugins

```bash
agentkit skills install --all          # all coding skills from agentkit-skills.json
agentkit plugins install dokumente     # document mode from agentkit-plugins.json
agentkit plugins install coding        # the same coding skills as a plugin, switched on/off as a group (agentkit-plugins.json)
agentkit run dokumente                 # start document mode (also available in the TUI and ACP)
agentkit skills list                   # see also plugins list, remove NAME and disable NAME
```

When you specify a name or `--all`, agentkit reads the latest stable release tag
once from the redirect of the `releases/latest` page. It asks the GitHub API, which
limits requests per IP address, only if that page cannot be reached. It downloads the package and `SHA256SUMS` over TLS
using that same tag, even if a new release appears between requests. It checks
the SHA-256 of the entire package before reading the JSON. If the lookup or a
download fails, the checksum entry is missing or malformed, or the hash differs,
nothing is installed or replaced. Older releases without `SHA256SUMS` also fail.

An existing local directory or package file takes precedence. For example,
`agentkit skills install ./folder` works offline without a release checksum.
Skills install to `~/.agentkit/skills/` and plugins to `~/.agentkit/plugins/`.
Plugins can contain skills, commands and roles as text. A plugin with hooks or
MCP servers is rejected.

If you already installed the coding skills flat and add the `coding` plugin, the flat copies remain active by default even if you disable the plugin. Plugin commands use their own installed skills. `plugins install` names the duplicates. Use `agentkit skills remove NAME` to remove a flat copy.
See the [agent framework README](agent_framework_rs/README.md) for details on
installing skills and plugins.

## Konfiguration: `~/.agentkit/config.json`

Der Rust-`agentkit` liest seine Zugangsdaten aus einer JSON-Datei im Benutzerverzeichnis —
`%USERPROFILE%\.agentkit\config.json` (Linux/macOS: `~/.agentkit/config.json`). Das
Setup-Skript legt sie an; von Hand geht es mit `agentkit config init`.

```jsonc
{
  "provider": "auto",                  // auto | azure | openai | openai/responses | anthropic | demo
  "azure": {
    "endpoint": "https://<DEINE-RESSOURCE>.openai.azure.com",
    "api_key": "<DEIN-AZURE-API-KEY>",
    "deployment": "<DEIN-DEPLOYMENT-NAME>",
    "api_version": "2024-10-21"
  },
  "openai": { "api_key": "", "model": "gpt-4o-mini" },
  "anthropic": { "api_key": "", "model": "" },   // model leer = claude-opus-5
  "models": {                          // benannte Modelle für --model NAME und /model NAME
    "schnell": { "provider": "openai", "model": "gpt-4o-mini" },
    "gross": { "provider": "anthropic", "model": "claude-opus-5" },
    "sol": { "provider": "openai/responses", "model": "gpt-6.2-sol" }  // fest Responses API
  },
  "env": {},                           // beliebige weitere Umgebungsvariablen
  "allow": []                          // Programme ohne Shell-Rückfrage, z. B. ["docker", "git"]
}
```

Only the three Azure values are required. **Placeholders in angle brackets are ignored**:
with a file that is not filled in, an interactive session runs in demo mode and a headless
run ends with exit 3, instead of a 401 from the endpoint.

`models` gibt Modellen einen Namen: `provider` (`azure`, `openai`, `openai/responses` =
OpenAI-Abschnitt fest auf der Responses API, oder `anthropic`) und
`model` (bei Azure das Deployment); die Zugangsdaten kommen aus dem Abschnitt des
Anbieters. `agentkit --model gross` startet mit diesem Eintrag, `/model gross` wechselt
in der laufenden Sitzung (REPL und TUI) dorthin, `/model` allein zeigt die Auswahl.

`allow` ist eine dauerhafte Freigabeliste für die `run_shell`-Rückfrage: Programme darin
(geprüft wird das **erste Wort** des Befehls, bei Ketten wie `cd x && cargo build` das
jedes Teilbefehls; mit `$(…)` oder Backticks wird immer gefragt) laufen künftig ohne
Nachfrage — auch in einem One-Shot-Lauf (`agentkit "…"`). Einträge kommen entweder von Hand oder über die
Antwort `[d]auerhaft` bei der Rückfrage bzw. `/permissions allow <programm>` im REPL. Ein
Blanko-„alles erlauben" gibt es hier bewusst nicht — dafür bleibt `-y/--yes`.

`"web_fetch": true` switches on the built-in `web_fetch` tool (feature `web`, built into
the release binaries): the agent may then fetch a public `http://` or `https://` URL with
GET and gets its text back. It is off by default; for a single run set
`AGENTKIT_WEB_FETCH=1` instead. Each fetch asks for approval like a shell command (the
command shown is `web_fetch <url>`; `allow: ["web_fetch"]` or `-y` skips the question).
Local and private network addresses are refused. Redirects are followed only on the
approved host; a redirect to another host is reported and needs a new fetch.

```powershell
agentkit config path     # wo liegt die Datei?
agentkit config init     # Vorlage anlegen (überschreibt nichts)
agentkit config show     # welche Werte sind wirksam? (Keys maskiert; Exit 3 = ein Lauf hätte keinen Anbieter)
agentkit config trust    # allow-Liste aus ./AGENTS.md für dieses Verzeichnis bestätigen
```

### Rangfolge

Die Datei ist die *unterste* Ebene — Projekte können sie überschreiben:

```text
echte Umgebungsvariable  >  .env im Arbeitsverzeichnis  >  ~/.agentkit/config.json
```

This keeps a project `.env` (for example with another deployment) in effect without
touching the global configuration. A `.env` does not set variables that start programs or
switch off prompts (`AGENTKIT_HOOKS`, `AGENTKIT_ALLOW`, `AGENTKIT_HOME`, `PATH`,
`LD_PRELOAD`, …) or move the user configuration of Git or another tool (`XDG_*`, `APPDATA`,
`DOCKER_CONFIG`, `KUBECONFIG`, …), nor `AGENTKIT_WEB_FETCH` (web access is the user's decision, not the
project's), and it can switch the shell sandbox on but not off (`AGENTKIT_SANDBOX`,
`AGENTKIT_SANDBOX_NO_TCP`); and if the `.env` sets only an endpoint without a key, the key comes from
`config.json` only for `localhost`. A commented template is in
[`agent_framework_rs/.env.example`](agent_framework_rs/.env.example) — copy it to `.env`
and fill it in (the benchmarks have their own:
[`agent_benchmarks/.env.example`](agent_benchmarks/.env.example)).

### Die zugrunde liegenden Variablen

`config.json` wird auf genau diese Umgebungsvariablen abgebildet — wer sie direkt setzt
(CI, Container, Python-CLI), braucht die Datei nicht:

| Variable | Bedeutung |
|---|---|
| `AZURE_OPENAI_API_KEY`      | aktiviert den Azure-Pfad |
| `AZURE_OPENAI_ENDPOINT`     | Azure-Endpoint |
| `AZURE_OPENAI_DEPLOYMENT`   | Azure-Deployment-Name |
| `AZURE_OPENAI_API_VERSION`  | optional (Default `2024-10-21`) |
| `OPENAI_API_KEY`            | aktiviert den OpenAI-Pfad |
| `OPENAI_MODEL`              | Modellname (Default `gpt-4o-mini`) |
| `ANTHROPIC_API_KEY`         | aktiviert den Anthropic-Pfad (native Messages API, Prompt-Caching) |
| `ANTHROPIC_MODEL`           | Modellname (Default `claude-opus-5`) |
| `ANTHROPIC_BASE_URL`        | optional: Proxy/Gateway statt `https://api.anthropic.com` |
| `ANTHROPIC_EFFORT`          | optional: `low` \| `medium` \| `high` \| `xhigh` \| `max` |
| `AGENTKIT_ALLOW`            | kommagetrennte Programme ohne `run_shell`-Rückfrage, z. B. `docker,git` |
| `AGENTKIT_CONNECT_RETRY`    | optional: seconds to keep retrying a failing connection to the model (e.g. `300`); default off |
| `AGENTKIT_WEB_FETCH`        | `1` switches on the `web_fetch` tool (`"web_fetch": true` in the file); default off |
