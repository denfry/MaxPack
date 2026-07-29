[CmdletBinding()]
param(
    [string]$WorkRoot = ".bench",
    [ValidateSet("fast", "max")]
    [string]$Profile = "max",
    [string]$Memory = "8G"
)

function Invoke-MeasuredProcess {
    param(
        [Parameter(Mandatory)]
        [string]$FilePath,
        [Parameter(Mandatory)]
        [string[]]$Arguments
    )

    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $FilePath
    $startInfo.UseShellExecute = $false
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    foreach ($argument in $Arguments) {
        [void]$startInfo.ArgumentList.Add($argument)
    }

    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $stopwatch = [Diagnostics.Stopwatch]::StartNew()
    if (-not $process.Start()) {
        throw "failed to start $FilePath"
    }
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $peakWorkingSet = 0L
    while (-not $process.WaitForExit(100)) {
        $process.Refresh()
        $peakWorkingSet = [math]::Max($peakWorkingSet, $process.WorkingSet64)
    }
    $process.WaitForExit()
    $stopwatch.Stop()
    if ($process.ExitCode -ne 0) {
        throw "$FilePath failed with exit code $($process.ExitCode): $($stderrTask.Result)"
    }
    [ordered]@{
        elapsedSeconds = [math]::Round($stopwatch.Elapsed.TotalSeconds, 6)
        peakWorkingSetBytes = $peakWorkingSet
        stdout = $stdoutTask.Result.Trim()
        stderr = $stderrTask.Result.Trim()
    }
}

$ErrorActionPreference = "Stop"
$corpusUrl = "https://sun.aei.polsl.pl/~sdeor/corpus/silesia.zip"
$corpusSha256 = "0626E25F45C0FFB5DC801F13B7C82A3B75743BA07E3A71835A41E3D9F63C77AF"
$corpusBytes = 211938580L
$zipPath = Join-Path $WorkRoot "silesia.zip"
$corpusPath = Join-Path $WorkRoot "silesia-corpus"
$runPath = Join-Path $WorkRoot ("run-" + (Get-Date -Format "yyyyMMdd-HHmmss"))

New-Item -ItemType Directory -Force -Path $WorkRoot | Out-Null
if (-not (Test-Path -LiteralPath $zipPath)) {
    Invoke-WebRequest -Uri $corpusUrl -OutFile $zipPath
}

$actualHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash
if ($actualHash -ne $corpusSha256) {
    throw "Silesia ZIP hash mismatch: expected $corpusSha256, got $actualHash"
}

if (-not (Test-Path -LiteralPath $corpusPath)) {
    Expand-Archive -LiteralPath $zipPath -DestinationPath $corpusPath
}
$actualBytes = (
    Get-ChildItem -LiteralPath $corpusPath -File |
        Measure-Object -Property Length -Sum
).Sum
if ($actualBytes -ne $corpusBytes) {
    throw "Silesia raw size mismatch: expected $corpusBytes, got $actualBytes"
}

cargo build --release --workspace
if ($LASTEXITCODE -ne 0) {
    throw "release build failed"
}

New-Item -ItemType Directory -Path $runPath | Out-Null
$archivePath = Join-Path $runPath "silesia.mxp"
$restorePath = Join-Path $runPath "restored"
$executable = Join-Path (Get-Location) "target/release/maxpack.exe"
if (-not (Test-Path -LiteralPath $executable)) {
    $executable = Join-Path (Get-Location) "target/release/maxpack"
}

$pack = Invoke-MeasuredProcess -FilePath $executable -Arguments @(
    "pack", $corpusPath, "-o", $archivePath, "--$Profile", "--verify",
    "--memory", $Memory
)
$test = Invoke-MeasuredProcess -FilePath $executable -Arguments @(
    "test", $archivePath
)
$unpack = Invoke-MeasuredProcess -FilePath $executable -Arguments @(
    "unpack", $archivePath, "-d", $restorePath
)

$result = [ordered]@{
    timestampUtc = (Get-Date).ToUniversalTime().ToString("o")
    corpusBytes = $corpusBytes
    archiveBytes = (Get-Item -LiteralPath $archivePath).Length
    ratioPercent = [math]::Round(
        (Get-Item -LiteralPath $archivePath).Length * 100.0 / $corpusBytes,
        6
    )
    profile = $Profile
    memory = $Memory
    pack = $pack
    test = $test
    unpack = $unpack
}
$resultPath = Join-Path $runPath "result.json"
$result | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $resultPath -Encoding utf8NoBOM
$result | ConvertTo-Json -Depth 5
