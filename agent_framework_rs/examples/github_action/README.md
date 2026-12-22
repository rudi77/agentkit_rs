# agentkit als GitHub Action

agentkit läuft als ein statisches Binary und hält einen festen Exit-Code-Vertrag ein. Damit
passt es ohne Umbau in einen Workflow: Die Action lädt das Release-Binary, führt einen Auftrag
aus, legt die Antwort als Output `result` ab und hängt sie auf Wunsch als Kommentar an den
Pull Request bzw. das Issue.

```yaml
- uses: actions/checkout@v4
- uses: rudi77/agentkit_rs@main
  with:
    provider: anthropic
    anthropic-api-key: ${{ secrets.ANTHROPIC_API_KEY }}
    prompt: "Aktualisiere die Versionsangaben in README.md auf 2.0."
```

Zwei vollständige Workflows zum Kopieren nach `.github/workflows/`:

| Datei | Auslöser | Was passiert |
|---|---|---|
| [`pr-review.yml`](pr-review.yml) | Pull Request geöffnet/aktualisiert | Review des Diffs als PR-Kommentar, nur lesend (`allow-shell: "false"`) |
| [`issue-fix.yml`](issue-fix.yml) | Label `agentkit` an einem Issue | Umsetzung auf eigenem Branch, Tests, Pull Request |

## Inputs

| Input | Default | Bedeutung |
|---|---|---|
| `prompt` | — | der Auftrag (Pflicht) |
| `provider` | `auto` | `auto` \| `azure` \| `openai` \| `anthropic` \| `demo` |
| `model` | leer | Modell bzw. Azure-Deployment |
| `anthropic-api-key`, `openai-api-key`, `openai-base-url`, `azure-openai-*` | leer | Zugangsdaten; nur ausgefüllte werden weitergegeben |
| `workspace` | `.` | Sandbox des Agenten |
| `allow-shell` | `"false"` | `"true"` = `run_shell` without asking (`-y`); nobody answers a prompt in the runner. Off: the agent refuses shell commands that no allowlist (`AGENTKIT_ALLOW`) permits |
| `scrub-env` | `"true"` | `run_shell` and MCP servers do not inherit the provider keys (`AGENTKIT_SCRUB_ENV`); agentkit itself still uses them |
| `max-steps` | `100` | Obergrenze der Loop-Schritte |
| `token-limit` | leer | Abbruch ab N gemessenen Tokens (Kostenbremse) |
| `extra-args` | leer | weitere Optionen, z. B. `--verify --no-subagents` |
| `comment` | `"false"` | Antwort als Kommentar an PR/Issue |
| `version` | `latest` | Release-Tag, z. B. `v0.31.0` |

Outputs: `result` (die Antwort) und `exit-code` (`0` ok, `1` Laufzeit, `2` API/Netz,
`3` Kontext, Konfiguration oder kein Modell-Anbieter). Bei einem Exit-Code ungleich 0 schlägt der Schritt fehl.

## Sicherheit

- **The prompt is input from outside.** The action passes it to agentkit through the
  environment, never by text substitution into a shell script, so an issue title cannot
  smuggle shell code into the runner. What it tells the **model** is a different question:
  with `allow-shell: "true"` the agent may run commands. That is why the shell is off by
  default, and why `issue-fix.yml`, which turns it on, triggers only on a label. Only
  collaborators with triage, write or admin access can set labels; give the triage role only
  to people you would also let run commands in your CI.
- **The provider keys sit in the environment of the step.** Without `scrub-env`, `run_shell` and
  MCP servers inherit them, so a prompt injection from issue or PR text can read them with `env`
  and carry them to the model, the trace and the job log. With `scrub-env: "true"` (the default)
  these child processes no longer get `AZURE_OPENAI_API_KEY`, `OPENAI_API_KEY` and
  `ANTHROPIC_API_KEY`; agentkit itself still uses them. Set `scrub-env: "false"` only if the
  commands the agent runs, for example a project's own tests, need the same keys.
  It is hygiene, not a sandbox: on Linux a shell child can still read the agent's own
  environment through `/proc`. It needs an agentkit release that reads `AGENTKIT_SCRUB_ENV`
  (the first release after v0.33.0); older binaries ignore it, so with `version` set to an
  older release only `allow-shell: "false"` keeps the keys away from shell commands.
- **Migration (defaults changed).** Earlier versions of the action defaulted to
  `allow-shell: "true"` and `scrub-env: "false"`. A workflow that lets the agent run commands
  (tests, builds) now sets `allow-shell: "true"`; a workflow whose commands need the provider
  keys sets `scrub-env: "false"`. Workflows that do not let the agent run commands, such as
  `pr-review.yml`, need no change. Without a shell the agent still has its file tools
  (`write_file`, `edit_file`), so a later step must not trust files in the workspace either.
- **Keine Secrets für fremde Forks.** `pull_request` bekommt bei Forks keine Secrets, und das
  ist richtig so. Niemals auf `pull_request_target` umstellen und dabei den Fork-Code
  auschecken.
- **Kosten deckeln.** `token-limit` bricht einen Lauf ab, sobald der gemessene Verbrauch
  über der Grenze liegt.
