# bash-Vervollständigung für agentkit.
# Einbinden:  source <(agentkit completions bash)
# Dauerhaft:  agentkit completions bash > /etc/bash_completion.d/agentkit
_agentkit() {
    local cur prev opts
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    opts="-w --workspace --ws --add-dir --allow-read -s --strategy --skills --agents --agents-only --session -c --continue --resume --model --reasoning-effort --wire-api --notify \
--provider --demo \
--max-steps --mode --no-subagents --swarm --no-swarm --swarm-spec --no-project-instructions \
-y --yes --steps --no-color -p --print \
--tui --repl --format --dry-run --verify --shell-timeout --max-context --json-retries \
--ctx --no-ctx --ctx-budget --ctx-policy --ctx-compaction-model --graph --graph-readonly --no-graph --consolidate --graph-scope --protect-paths --trace --usage-file --token-limit --hooks --sandbox --sandbox-no-tcp \
--mcp-config --mcp --no-mcp \
--system --system-file --profile --upgrade -h --help -V --version \
--tools --check --schema --each -j --jobs --patch --cache --timeout -f --file -o --output -q --quiet"
    # --image is for one-shot prompts; these modes reject it.
    [[ "${COMP_WORDS[1]}" =~ ^(acp|mcp-serve)$ || " ${COMP_WORDS[*]} " =~ " "(--tui|--repl)" " ]] || opts="$opts --image"
    # Erstes Wort: auch die Verben `completions`/`read-pdf`/`config`/`work` anbieten.
    if [ "$COMP_CWORD" -eq 1 ]; then
        COMPREPLY=( $(compgen -W "completions read-pdf config work viz graph workspace checkpoints skills plugins mcp-serve acp gateway run $opts" -- "$cur") )
        return 0
    fi
    case "$prev" in
        completions) COMPREPLY=( $(compgen -W "bash zsh fish powershell" -- "$cur") ); return 0;;
        read-pdf) COMPREPLY=( $(compgen -f -- "$cur") ); return 0;;
        config) COMPREPLY=( $(compgen -W "show path init" -- "$cur") ); return 0;;
        work) COMPREPLY=( $(compgen -W "create list run resume status items events watch budget pause cancel cleanup add-items edit-item delete-item retry approve reject migrate" -- "$cur") ); return 0;;
        viz) COMPREPLY=( $(compgen -W "--trace --trace-file --work --graph --port --open" -- "$cur") ); return 0;;
        skills) COMPREPLY=( $(compgen -W "list install remove pack help" -- "$cur") ); return 0;;
        checkpoints) COMPREPLY=( $(compgen -W "purge" -- "$cur") ); return 0;;
        purge) if [ "${COMP_WORDS[1]}" = checkpoints ]; then
                   COMPREPLY=( $(compgen -W "--all -w --workspace" -- "$cur") ); return 0
               fi;;
        plugins) COMPREPLY=( $(compgen -W "list install remove enable disable pack help" -- "$cur") ); return 0;;
        acp) COMPREPLY=( $(compgen -W "--listen --connect --dir $opts" -- "$cur") ); return 0;;
        # Only as the verb: after `-w graph`, `graph` is a directory name.
        graph) if [ "$COMP_CWORD" -eq 2 ]; then
                   COMPREPLY=( $(compgen -W "status list show forget merge rename doctor trust promote" -- "$cur") ); return 0
               fi;;
        doctor) if [ "$COMP_CWORD" -eq 3 ] && [ "${COMP_WORDS[1]}" = graph ]; then
                    COMPREPLY=( $(compgen -W "--repair" -- "$cur") ); return 0
                fi;;
        -s|--strategy) COMPREPLY=( $(compgen -W "react plan_execute" -- "$cur") ); return 0;;
        --provider) COMPREPLY=( $(compgen -W "auto azure openai openai/responses anthropic demo" -- "$cur") ); return 0;;
        --wire-api) COMPREPLY=( $(compgen -W "chat responses" -- "$cur") ); return 0;;
        --format) COMPREPLY=( $(compgen -W "text json stream-json" -- "$cur") ); return 0;;
        --tools) COMPREPLY=( $(compgen -W "none read_only read_file,grep,glob_files" -- "$cur") ); return 0;;
        run) COMPREPLY=( $(compgen -W "$(agentkit run 2>/dev/null)" -- "$cur") ); return 0;;
        --cache) COMPREPLY=( $(compgen -d -- "$cur") ); return 0;;
        --image) COMPREPLY=( $(compgen -f -- "$cur") ); return 0;;
        --schema|-f|--file|-o|--output) COMPREPLY=( $(compgen -f -- "$cur") ); return 0;;
        -w|--workspace|--add-dir|--allow-read|--skills|--agents|--ctx|--graph|--trace|--trace-file|--work) COMPREPLY=( $(compgen -d -- "$cur") ); return 0;;
        --session|--usage-file|--mcp-config|--system-file|--profile|--ctx-policy) COMPREPLY=( $(compgen -f -- "$cur") ); return 0;;
    esac
    if [[ "$cur" == -* ]]; then
        COMPREPLY=( $(compgen -W "$opts" -- "$cur") )
    else
        COMPREPLY=( $(compgen -f -- "$cur") )
    fi
}
complete -F _agentkit agentkit
