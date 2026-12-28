# PowerShell-Vervollständigung für agentkit.
# Einbinden:  agentkit completions powershell | Out-String | Invoke-Expression
# Dauerhaft:  agentkit completions powershell >> $PROFILE
Register-ArgumentCompleter -Native -CommandName agentkit -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)
    $opts = @(
        'completions','read-pdf','config','work','viz','graph','workspace','checkpoints','skills','plugins','mcp-serve','acp','gateway','run','-w','--workspace','--ws','--add-dir','--allow-read','-s','--strategy','--skills','--agents','--agents-only','--session','-c','--continue','--resume','--model','--reasoning-effort','--wire-api','--notify',
        '--provider','--demo','--max-steps','--mode','--no-subagents','--swarm','--no-swarm','--swarm-spec','--no-project-instructions',
        '-y','--yes','--steps','--no-color','-p','--print','--tui','--repl','--format',
        '--dry-run','--verify','--shell-timeout','--max-context','--json-retries',
        '--ctx','--no-ctx','--ctx-budget','--ctx-policy','--ctx-compaction-model','--graph','--graph-readonly','--no-graph','--consolidate','--graph-scope','--protect-paths','--trace','--usage-file','--token-limit','--hooks','--sandbox','--sandbox-no-tcp',
        '--mcp-config','--mcp','--no-mcp',
        '--system','--system-file','--profile','--upgrade','-h','--help','-V','--version',
        '--tools','--check','--schema','--each','-j','--jobs','--patch','--cache','--timeout',
        '-f','--file','-o','--output','-q','--quiet'
    )
    $tokens = $commandAst.CommandElements
    # --image is for one-shot prompts; these modes reject it.
    if ("$($tokens[1])" -notin 'acp','mcp-serve' -and -not ($tokens | Where-Object { "$_" -in '--tui','--repl' })) { $opts += '--image' }
    # Bei nachfolgendem Leerzeichen ist $wordToComplete leer -> das vorherige Wort ist das
    # LETZTE Element; beim Teilwort das VORLETZTE. Sonst greift die Werte-Completion nicht.
    $prevIndex = if ([string]::IsNullOrEmpty($wordToComplete)) { $tokens.Count - 1 } else { $tokens.Count - 2 }
    $prev = if ($prevIndex -ge 0) { $tokens[$prevIndex].ToString() } else { '' }
    $values = switch ($prev) {
        'completions' { @('bash','zsh','fish','powershell') }
        'config'      { @('show','path','init') }
        'work'        { @('create','list','run','resume','status','items','events','watch','budget','pause','cancel','cleanup','add-items','edit-item','delete-item','retry','approve','reject','migrate') }
        # Only as the verb: after `-w graph`, `graph` is a directory name.
        'graph'       { if ($prevIndex -eq 1) { @('status','list','show','forget','merge','rename','doctor','trust','promote') } else { $opts } }
        'doctor'      { if ($prevIndex -eq 2 -and $tokens[1].ToString() -eq 'graph') { @('--repair') } else { $opts } }
        'viz'         { @('--trace','--trace-file','--work','--graph','--port','--open') }
        'skills'      { @('list','install','remove','pack','help') }
        'checkpoints' { @('purge') }
        'purge'       { if ($prevIndex -eq 2 -and $tokens[1].ToString() -eq 'checkpoints') { @('--all','-w','--workspace') } else { $opts } }
        'plugins'     { @('list','install','remove','enable','disable','pack','help') }
        'acp'         { @('--listen','--connect','--dir') }
        '-s'          { @('react','plan_execute') }
        '--strategy'  { @('react','plan_execute') }
        '--provider'  { @('auto','azure','openai','openai/responses','anthropic','demo') }
        '--wire-api'  { @('chat','responses') }
        '--format'    { @('text','json','stream-json') }
        '--tools'     { @('none','read_only') }
        default       { $opts }
    }
    $values | Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object {
        [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
    }
}
