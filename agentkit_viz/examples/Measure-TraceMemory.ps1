#requires -Version 7.3
# Run once per sample so each viewer starts with a fresh working set peak.
param(
    [Parameter(Mandatory)] [string] $Agentkit,
    [ValidateRange('Positive')] [int] $Events = 25000,
    [ValidateRange('Positive')] [int] $ResultBytes = 4096
)

$ErrorActionPreference = 'Stop'
$start = [Diagnostics.ProcessStartInfo]::new((Resolve-Path -LiteralPath $Agentkit).Path)
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.RedirectStandardOutput = $true
$start.RedirectStandardError = $true
$handler = [Net.Http.HttpClientHandler]::new()
$handler.UseProxy = $false
$handler.AllowAutoRedirect = $false
$client = [Net.Http.HttpClient]::new($handler)
$dir = [IO.Directory]::CreateTempSubdirectory('viz-memory-')
$trace = Join-Path $dir.FullName 'trace-memory.jsonl'
$viewer = $null
try {
    # Keep directory discovery identical for the empty and populated trace.
    [IO.File]::WriteAllText($trace, '')
    foreach ($arg in 'viz', '--port', '0', '--trace', $dir.FullName) {
        $start.ArgumentList.Add($arg)
    }
    $viewer = [Diagnostics.Process]::Start($start)
    $viewer.BeginErrorReadLine()
    $startup = $viewer.StandardOutput.ReadLineAsync()
    $url = $startup.WaitAsync([TimeSpan]::FromSeconds(15)).GetAwaiter().GetResult()
    if ($url -notmatch '^(http://127\.0\.0\.1:\d+)/([?]t=[0-9a-f]+)$') {
        throw 'Expected a loopback URL from agentkit viz. Check the binary and its viz feature.'
    }
    $runs = "$($Matches[1])/api/runs$($Matches[2])"
    $all = "$($Matches[1])/api/events$($Matches[2])&since=0"
    $empty = $client.GetStringAsync($runs).GetAwaiter().GetResult() | ConvertFrom-Json
    if ($empty.active_name -ne 'trace-memory.jsonl' -or $empty.events -ne 0 -or $empty.error) {
        throw 'Expected the viewer to select the empty trace.'
    }
    $viewer.Refresh()
    $baseline = $viewer.WorkingSet64

    # Generate outside the measured process. Fixed-width ASCII makes payload size exact.
    $result = 'x' * $ResultBytes
    $writer = [IO.StreamWriter]::new($trace)
    try {
        $writer.NewLine = "`n"
        for ($i = 1; $i -le $Events; $i++) {
            $writer.WriteLine('{"schema_version":"1","seq":' + $i + ',"at_ms":' + (1700000000000 + $i) +
                ',"task_id":-1,"source":"","call_id":"c' + $i + '","etype":"tool_result",' +
                '"data":{"tool_result":{"name":"read_file","result":"' + $result + '"}}}')
        }
    } finally {
        $writer.Dispose()
    }

    $loaded = $client.GetStringAsync($runs).GetAwaiter().GetResult() | ConvertFrom-Json
    if ($loaded.error -or $loaded.skipped_lines -ne 0 -or $loaded.events -ne $Events -or $loaded.last_seq -ne $Events) {
        throw "Expected $Events complete events. Viewer reported $($loaded | ConvertTo-Json -Compress)"
    }
    $viewer.Refresh()
    $resident = $viewer.WorkingSet64
    $loadPeak = $viewer.PeakWorkingSet64

    # The browser requests the entire backlog when it first selects a trace.
    $stream = $client.GetStreamAsync($all).GetAwaiter().GetResult()
    $poll = $null
    try {
        $poll = [System.Text.Json.JsonDocument]::Parse($stream)
        $count = $poll.RootElement.GetProperty('events').GetArrayLength()
        if ($count -ne $Events) {
            throw "Expected $Events events from the first poll, received $count."
        }
    } finally {
        if ($poll) { $poll.Dispose() }
        $stream.Dispose()
    }
    $viewer.Refresh()
    [pscustomobject]@{
        Events = $Events
        ResultBytes = $ResultBytes
        TraceMiB = [math]::Round((Get-Item -LiteralPath $trace).Length / 1MB, 2)
        BaselineMiB = [math]::Round($baseline / 1MB, 2)
        LoadedMiB = [math]::Round($resident / 1MB, 2)
        LoadPeakMiB = [math]::Round($loadPeak / 1MB, 2)
        FirstPollPeakMiB = [math]::Round($viewer.PeakWorkingSet64 / 1MB, 2)
    }
} finally {
    $client.Dispose()
    if ($viewer) {
        if (!$viewer.HasExited) { $viewer.Kill() }
        $viewer.WaitForExit()
        $viewer.Dispose()
    }
    [IO.File]::Delete($trace)
    $dir.Delete()
}
