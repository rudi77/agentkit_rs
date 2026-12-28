#compdef agentkit
# zsh-Vervollständigung für agentkit.
# Einbinden:  agentkit completions zsh > "${fpath[1]}/_agentkit"  (dann `compinit`)
_agentkit() {
    local -a opts
    # Wort direkt nach `work` -> dessen Unterkommandos anbieten (analog zum
    # bash-`case "$prev"`); alles andere fällt auf die normale Options-/
    # Datei-Vervollständigung unten durch.
    local prev="${words[CURRENT-1]}"
    if [[ "$prev" == "work" ]]; then
        _values 'work-unterkommando' create list run resume status items events watch budget pause cancel cleanup add-items edit-item delete-item retry approve reject migrate
        return
    fi
    if [[ "$prev" == "viz" ]]; then
        _values 'viz-option' --trace --trace-file --work --graph --port --open
        return
    fi
    if [[ "$prev" == "acp" ]]; then
        _values 'acp-option' --listen --connect --dir
        return
    fi
    if [[ "$prev" == "checkpoints" ]]; then
        _values 'checkpoints-unterkommando' purge
        return
    fi
    if [[ "$prev" == "purge" && "${words[2]}" == "checkpoints" ]]; then
        _values 'purge-option' --all -w --workspace
        return
    fi
    # Only as the verb: after `-w graph`, `graph` is a directory name.
    if [[ "$prev" == "graph" && $CURRENT -eq 3 ]]; then
        _values 'graph-unterkommando' status list show forget merge rename doctor trust promote
        return
    fi
    if [[ "$prev" == "doctor" && $CURRENT -eq 4 && "${words[2]}" == "graph" ]]; then
        _values 'doctor-option' --repair
        return
    fi
    opts=(
        '1:verb:(completions read-pdf config work viz graph workspace checkpoints skills plugins mcp-serve acp gateway run)'
        '-w[Arbeitsverzeichnis]:dir:_files -/'
        '--workspace[Arbeitsverzeichnis]:dir:_files -/'
        '--ws[load a stored workspace]:name:'
        '*--add-dir[further working directory]:dir:_files -/'
        '*--allow-read[further directory, read only]:dir:_files -/'
        '-s[Strategy]:strategy:(react plan_execute)'
        '--strategy[Strategy]:strategy:(react plan_execute)'
        '--skills[Skills-Verzeichnis]:dir:_files -/'
        '--agents[Custom-Rollen-Verzeichnis]:dir:_files -/'
        '--agents-only[Rollen aus --agents ersetzen die eingebauten]'
        '--session[Session-Datei (Resume)]:file:_files'
        '--model[Modell überschreiben]:name:'
        '--reasoning-effort[Denktiefe für OpenAI und Azure]:stufe:'
        '--wire-api[wire format of the provider openai]:format:(chat responses)'
        '--notify[Glocke/Desktop-Meldung bei langen Läufen]'
        '(-c --continue)'{-c,--continue}'[jüngste Sitzung dieses Projekts fortsetzen]'
        '--resume[Sitzung aus der Liste auswählen]'
        '--provider[LLM-Anbieter]:provider:(auto azure openai openai/responses anthropic demo)'
        '--demo[Demo-Modus erzwingen]'
        '--max-steps[Max. Loop-Schritte]:n:'
        '--mode[Sitzungs-Modus]:mode:(nachfragen auto plan)'
        '--no-subagents[disable the task and swarm tools]'
        '--swarm[swarm-Tool dazugeben]'
        '--no-swarm[swarm-Tool nicht dazugeben (Default)]'
        '--swarm-spec[prescribe a part of every swarm (JSON file)]:file:_files'
        '--no-project-instructions[AGENTS.md nicht laden]'
        '-y[Shell ohne Rückfrage]'
        '--yes[Shell ohne Rückfrage]'
        '--steps[Schritt-Grenzen anzeigen]'
        '--no-color[Farbe aus]'
        '-p[Nur finale Antwort]'
        '--print[Nur finale Antwort]'
        '--tui[Terminal-UI]'
        '--repl[Interaktive Session]'
        '--format[Ausgabeformat]:format:(text json stream-json)'
        '--tools[Werkzeuge (none oder Liste)]:tools:(none read_only)'
        '--check[Ja/Nein-Prüfung als Exit-Code]'
        '--schema[Antwort nach JSON-Schema]:file:_files'
        '--each[Jede stdin-Zeile ein Auftrag]'
        '(-j --jobs)'{-j,--jobs}'[Parallele Aufträge mit --each]:n:'
        '--patch[Unified Diff statt Schreiben]'
        '--cache[Ergebnis-Cache]:dir:_files -/'
        '--timeout[Laufzeit-Obergrenze]:dauer:'
        '*'{-f,--file}'[Datei als Kontext]:file:_files'
        '(-o --output)'{-o,--output}'[Resultat in Datei]:file:_files'
        '(-q --quiet)'{-q,--quiet}'[stderr stumm]'
        '--dry-run[Schreibvorgänge blockieren]'
        '--verify[Vor dem Abschluss selbst verifizieren]'
        '--shell-timeout[Timeout für run_shell (Sekunden)]:n:'
        '--ctx[Kontext-Management-Verzeichnis]:dir:_files -/'
        '--no-ctx[kein Kontext-Management in diesem Lauf]'
        '--ctx-budget[Kontext-Budget (Tokens)]:n:'
        '--ctx-policy[Kontext-Policy (JSON)]:file:_files'
        '--ctx-compaction-model[Modell für die Verdichtung]:name:'
        '--graph[Wissensgraph-Verzeichnis]:dir:_files -/'
        '--graph-readonly[Graph nur lesen]'
        '--no-graph[kein Gedächtnis in diesem Lauf]'
        '--consolidate[am Sitzungsende Aussagen aus dem Verlauf bilden]'
        '--graph-scope[Arbeits-Scope im Gedächtnis]:name:'
        '--protect-paths[schreibgeschützte Pfadmuster (kommagetrennt)]:muster:'
        '--trace[Ereignisstrom als NDJSON mitschreiben]:dir:_files -/'
        '--usage-file[write the measured token usage as JSON]:file:_files'
        '--token-limit[Abbruch ab N gemessenen Tokens]:n:'
        '--hooks[Hook-Datei (JSON)]:file:_files'
        '--sandbox[Linux only: shell commands write only to workspace, added dirs, temp dir]'
        '--sandbox-no-tcp[Linux 6.7+: --sandbox plus no TCP bind or connect for shell commands]'
        '--max-context[Kontext-Limit (Tokens)]:n:'
        '--json-retries[JSON-Versuche]:n:'
        '--mcp-config[MCP-Config]:file:_files'
        '--mcp[MCP-Server-Allowlist]:name:'
        '--no-mcp[MCP aus]'
        '--system[Zusatz-System-Prompt]:text:'
        '--system-file[System-Prompt-Datei]:file:_files'
        '--profile[Config-Bündel (JSON)]:file:_files'
        '--upgrade[Selbst-Update]::version:'
        '-h[Hilfe]'
        '--help[Hilfe]'
        '-V[Version]'
        '--version[Version]'
        '*:Auftrag:_files'
    )
    # --image is for one-shot prompts; these modes reject it.
    [[ "${words[2]}" == (acp|mcp-serve) ]] || opts+=('(--tui --repl)*--image[Attach an image to the prompt]:file:_files')
    _arguments -s $opts
}
_agentkit "$@"
