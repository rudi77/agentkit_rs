# Test ranking and the JSON sent to the comparison agent without a model.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '../modules/logwatch-helpers.ps1')
$ledger = Join-Path ([System.IO.Path]::GetTempPath()) ("logwatch_{0}.jsonl" -f [guid]::NewGuid())
try {
    $finding = [pscustomobject]@{ signatur = 'HTTP 500.19 /api/v2/orders' }
    $empty = @(Get-ComparisonInput -MemoryPath $ledger -Befunde @($finding))
    if ($empty.Count -ne 1 -or $empty[0].prior.Count -ne 0 -or (Test-Path $ledger)) {
        throw 'A first run must see an empty history without creating it.'
    }

    @(
        '{"text":"HTTP first","tags":[]}'
        '{"text":"HTTP second","tags":[]}'
        '{"text":"HTTP third","tags":[]}'
        '{"text":"http full","tags":["500.19","/api/v2/orders"]}'
    ) | Set-Content -LiteralPath $ledger -Encoding utf8
    $before = Get-Content -LiteralPath $ledger -Raw
    $batch = @(Get-ComparisonInput -MemoryPath $ledger -Befunde @($finding))
    $json = ConvertTo-Json -InputObject $batch -Depth 8
    $parsed = $json | ConvertFrom-Json -NoEnumerate
    if ($parsed -isnot [array] -or $parsed.Count -ne 1 -or $parsed[0].finding.signatur -ne $finding.signatur) {
        throw 'A single finding must stay in the input array.'
    }
    if (($parsed[0].prior -join ',') -ne 'http full,HTTP first,HTTP second') {
        throw 'Expected the best match first, then the earliest two tied matches.'
    }
    if ((Get-Content -LiteralPath $ledger -Raw) -ne $before) {
        throw 'Comparison modified the ledger.'
    }
}
finally {
    Remove-Item -LiteralPath $ledger -ErrorAction SilentlyContinue
}
