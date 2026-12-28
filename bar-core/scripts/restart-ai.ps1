# Start/stop the local speech services bar-core needs: STT (whisper.cpp server)
# and TTS (piper HTTP server). The dialog LLM is a cloud provider (llm.provider in
# config.yaml), so llama-server is no longer managed here.
# Host/port/language come from stt.local.*, binaries from stt.server.* and
# tts.local.* (BAR_* environment variables override either).
# An empty tts.local.base_url keeps the old behaviour: bar-core spawns the piper
# CLI per reply, which pays for a model load every answer.
param(
    [ValidateSet("start", "stop", "restart", "status")]
    [string]$Action = "restart",

    [ValidateSet("all", "stt", "tts")]
    [string]$Component = "all",

    [string]$ConfigPath = "",
    [string]$WhisperServer = "",
    [string]$WhisperModel = "",
    [string]$PiperPython = "",
    [int]$WhisperThreads = 0,
    [int]$StartupTimeoutSec = 120
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
if (-not $ConfigPath) {
    $ConfigPath = Join-Path $Root "config.yaml"
}
$LogDir = Join-Path $Root "data\logs"

function Get-ConfigValue {
    param(
        [string]$Section,
        [string]$Key
    )
    if (-not (Test-Path -LiteralPath $ConfigPath)) {
        return $null
    }
    $inSection = $false
    $keyPattern = "^\s+" + [regex]::Escape($Key) + ":\s*(.*)$"
    foreach ($line in Get-Content -LiteralPath $ConfigPath) {
        if ($line -match '^([A-Za-z0-9_]+):\s*(#.*)?$') {
            $inSection = ($Matches[1] -eq $Section)
            continue
        }
        if ($inSection -and $line -match $keyPattern) {
            $value = $Matches[1].Trim()
            $value = ($value -replace '\s+#.*$', '').Trim()
            if ($value.Length -ge 2) {
                if (($value.StartsWith('"') -and $value.EndsWith('"')) -or
                    ($value.StartsWith("'") -and $value.EndsWith("'"))) {
                    $value = $value.Substring(1, $value.Length - 2)
                }
            }
            if ($value) {
                return $value
            }
        }
    }
    return $null
}

function Resolve-Setting {
    param(
        [string]$Value,
        [string]$EnvName,
        [string]$Section,
        [string]$Key,
        [string]$Default = ""
    )
    if ($Value) { return $Value }
    $envValue = [Environment]::GetEnvironmentVariable($EnvName)
    if ($envValue) { return $envValue }
    $cfgValue = Get-ConfigValue -Section $Section -Key $Key
    if ($cfgValue) { return $cfgValue }
    return $Default
}

function Quote-Arg {
    param([string]$Value)
    if ($Value -match '[\s"]') {
        return '"' + ($Value -replace '"', '\"') + '"'
    }
    return $Value
}

# --- STT settings ---

$SttBaseUrl = Resolve-Setting -Value "" -EnvName "BAR_STT_BASE_URL" -Section "stt" -Key "base_url" -Default "http://127.0.0.1:8082"
$SttBaseUri = [Uri]$SttBaseUrl
$SttHost = $SttBaseUri.Host
$SttPort = if ($SttBaseUri.Port -gt 0) { $SttBaseUri.Port } else { 8082 }
$SttRoot = "{0}://{1}:{2}" -f $SttBaseUri.Scheme, $SttHost, $SttPort
$SttLanguage = Resolve-Setting -Value "" -EnvName "BAR_STT_LANGUAGE" -Section "stt" -Key "language" -Default "ru"

# sherpa-onnx streaming server: started by its own launcher, only reported here.
# The full voice phase transcribes through it and falls back to whisper without it.
$SttStreamUrl = Resolve-Setting -Value "" -EnvName "BAR_STT_STREAM_URL" -Section "stt" -Key "stream_url" -Default ""

$WhisperServer = Resolve-Setting -Value $WhisperServer -EnvName "BAR_WHISPER_SERVER" -Section "stt" -Key "binary_path"
$WhisperModel = Resolve-Setting -Value $WhisperModel -EnvName "BAR_WHISPER_MODEL" -Section "stt" -Key "model_path"

if ($WhisperThreads -gt 0) {
    $WhisperThreadsValue = $WhisperThreads
} else {
    $WhisperThreadsValue = [int](Resolve-Setting -Value "" -EnvName "BAR_WHISPER_THREADS" -Section "stt" -Key "threads" -Default "4")
}

$SttOutLog = Join-Path $LogDir "whisper-server.log"
$SttErrLog = Join-Path $LogDir "whisper-server.err.log"

# --- TTS settings ---

$PiperExe = Resolve-Setting -Value "" -EnvName "BAR_PIPER_EXE" -Section "tts" -Key "binary_path"
$PiperModelDir = Resolve-Setting -Value "" -EnvName "BAR_PIPER_MODEL_DIR" -Section "tts" -Key "model_dir"
$PiperVoice = Resolve-Setting -Value "" -EnvName "BAR_PIPER_VOICE" -Section "tts" -Key "voice"

# First indented `base_url:` inside the `tts:` block, i.e. `tts.local.base_url`:
# config.yaml writes `local:` before `cloud:`.
$TtsBaseUrl = Resolve-Setting -Value "" -EnvName "BAR_TTS_BASE_URL" -Section "tts" -Key "base_url" -Default ""
if (-not $PiperPython) {
    $PiperPython = [Environment]::GetEnvironmentVariable("BAR_PIPER_PYTHON")
}

$TtsHost = ""
$TtsPort = 0
$TtsRoot = ""
if ($TtsBaseUrl) {
    $TtsBaseUri = [Uri]$TtsBaseUrl
    $TtsHost = $TtsBaseUri.Host
    $TtsPort = if ($TtsBaseUri.Port -gt 0) { $TtsBaseUri.Port } else { 5009 }
    $TtsRoot = "{0}://{1}:{2}" -f $TtsBaseUri.Scheme, $TtsHost, $TtsPort
}

$TtsOutLog = Join-Path $LogDir "piper-server.log"
$TtsErrLog = Join-Path $LogDir "piper-server.err.log"

# --- STT helpers ---

function Get-WhisperProcesses {
    if (-not $WhisperServer) { return @() }
    $target = [System.IO.Path]::GetFullPath($WhisperServer)
    return @(Get-Process -Name "whisper-server" -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and ([System.IO.Path]::GetFullPath($_.Path) -ieq $target) })
}

function Get-PortOwner {
    param([int]$Port)
    try {
        $conn = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($conn) { return $conn.OwningProcess }
    } catch {
    }
    return $null
}

# whisper.cpp's server builds without a /health route, so readiness is the
# listening socket plus a live process; the HTTP probe is only reported.
function Test-SttReady {
    if (-not (Get-PortOwner -Port $SttPort)) { return $false }
    if (@(Get-WhisperProcesses).Count -eq 0) { return $false }
    return $true
}

function Show-SttStatus {
    $ready = Test-SttReady
    $procs = @(Get-WhisperProcesses)
    $pids = if ($procs.Count -gt 0) { ($procs | ForEach-Object { $_.Id }) -join "," } else { "none" }
    $inferred = "unknown"
    try {
        $resp = Invoke-WebRequest -Uri "$SttRoot/" -UseBasicParsing -TimeoutSec 2 -ErrorAction Stop
        $inferred = "http {0}" -f [int]$resp.StatusCode
    } catch {
        if ($_.Exception.Response) { $inferred = "http {0}" -f [int]$_.Exception.Response.StatusCode }
        else { $inferred = "no answer" }
    }
    if ($SttStreamUrl) {
        $streamUri = [Uri]$SttStreamUrl
        $streamPort = if ($streamUri.Port -gt 0) { $streamUri.Port } else { 6006 }
        $streamOwner = Get-PortOwner -Port $streamPort
        if ($streamOwner) {
            Write-Host ("STT: stream server up (pid={0}, {1})" -f $streamOwner, $SttStreamUrl)
        } else {
            Write-Host ("STT: stream server DOWN ({0}) - full phase falls back to whisper" -f $SttStreamUrl)
        }
    }
    if ($ready) {
        Write-Host ("STT: ready (pid={0}, {1}, model={2}, lang={3}, root={4})" -f $pids, $SttRoot, $WhisperModel, $SttLanguage, $inferred)
        return $true
    }
    Write-Host ("STT: down (pid={0}, {1}, {2})" -f $pids, $SttRoot, $inferred)
    return $false
}

function Stop-Stt {
    $procs = @(Get-WhisperProcesses)
    if ($procs.Count -eq 0) {
        Write-Host "STT: not running"
        return
    }
    foreach ($p in $procs) {
        Write-Host ("STT: stopping pid {0}" -f $p.Id)
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
    }
    $deadline = (Get-Date).AddSeconds(10)
    while ((Get-Date) -lt $deadline) {
        if (@(Get-WhisperProcesses).Count -eq 0) { break }
        Start-Sleep -Milliseconds 200
    }
    $left = @(Get-WhisperProcesses)
    if ($left.Count -gt 0) {
        throw ("STT: failed to stop pid {0}" -f (($left | ForEach-Object { $_.Id }) -join ","))
    }
    Write-Host "STT: stopped"
}

function Start-Stt {
    if (-not $WhisperServer) {
        throw "STT: set stt.server.binary_path in config.yaml or pass -WhisperServer / BAR_WHISPER_SERVER"
    }
    if (-not $WhisperModel) {
        throw "STT: set stt.server.model_path in config.yaml or pass -WhisperModel / BAR_WHISPER_MODEL"
    }
    $WhisperServer = [System.IO.Path]::GetFullPath($WhisperServer)
    $WhisperModel = [System.IO.Path]::GetFullPath($WhisperModel)
    if (-not (Test-Path -LiteralPath $WhisperServer)) {
        throw "STT: whisper-server not found: $WhisperServer"
    }
    if (-not (Test-Path -LiteralPath $WhisperModel)) {
        throw "STT: model not found: $WhisperModel"
    }

    $existing = @(Get-WhisperProcesses)
    if ($existing.Count -gt 0) {
        if (Test-SttReady) {
            Write-Host ("STT: already running (pid={0}, {1})" -f $existing[0].Id, $SttRoot)
            return
        }
        Write-Host "STT: stale whisper-server process found, restarting"
        Stop-Stt
    }

    $owner = Get-PortOwner -Port $SttPort
    if ($owner) {
        throw ("STT: port {0} is already in use by pid {1}" -f $SttPort, $owner)
    }

    New-Item -ItemType Directory -Path $LogDir -Force | Out-Null
    $serverArgs = @(
        (Quote-Arg "-m"), (Quote-Arg $WhisperModel),
        (Quote-Arg "--host"), (Quote-Arg $SttHost),
        (Quote-Arg "--port"), (Quote-Arg ([string]$SttPort)),
        (Quote-Arg "-l"), (Quote-Arg $SttLanguage),
        (Quote-Arg "-t"), (Quote-Arg ([string]$WhisperThreadsValue)),
        (Quote-Arg "-nc")
    )
    Write-Host ("STT: starting {0} on {1} model={2} lang={3} threads={4}" -f $WhisperServer, $SttRoot, $WhisperModel, $SttLanguage, $WhisperThreadsValue)
    $proc = Start-Process -FilePath $WhisperServer `
        -ArgumentList $serverArgs `
        -WorkingDirectory (Split-Path -Parent $WhisperServer) `
        -WindowStyle Hidden `
        -RedirectStandardOutput $SttOutLog `
        -RedirectStandardError $SttErrLog `
        -PassThru

    $deadline = (Get-Date).AddSeconds($StartupTimeoutSec)
    while ((Get-Date) -lt $deadline) {
        if ($proc.HasExited) {
            $tail = ""
            if (Test-Path -LiteralPath $SttErrLog) {
                $tail = (Get-Content -LiteralPath $SttErrLog -Tail 20 -ErrorAction SilentlyContinue) -join "`n"
            }
            throw ("STT: whisper-server exited with code {0}. See {1}`n{2}" -f $proc.ExitCode, $SttErrLog, $tail)
        }
        if (Get-PortOwner -Port $SttPort) {
            Write-Host ("STT: listening on {0} (pid={1}, logs: {2})" -f $SttRoot, $proc.Id, $LogDir)
            return
        }
        Start-Sleep -Milliseconds 400
    }

    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    throw ("STT: port {0} not listening after {1}s" -f $SttPort, $StartupTimeoutSec)
}

# --- TTS helpers ---

function Get-PiperPaths {
    if (-not $PiperExe) {
        throw "TTS: set tts.local.binary_path in config.yaml (or BAR_PIPER_EXE)"
    }
    if (-not $PiperModelDir) {
        throw "TTS: set tts.local.model_dir in config.yaml (or BAR_PIPER_MODEL_DIR)"
    }
    if (-not $PiperVoice) {
        throw "TTS: set tts.local.voice in config.yaml (or BAR_PIPER_VOICE)"
    }
    $exe = [System.IO.Path]::GetFullPath($PiperExe)
    if (-not (Test-Path -LiteralPath $exe)) {
        throw "TTS: piper not found: $exe"
    }
    $modelDir = [System.IO.Path]::GetFullPath($PiperModelDir)
    if (-not (Test-Path -LiteralPath $modelDir)) {
        throw "TTS: model dir not found: $modelDir"
    }
    $voiceFile = $PiperVoice
    if (-not $voiceFile.EndsWith(".onnx", [System.StringComparison]::OrdinalIgnoreCase)) {
        $voiceFile = "$voiceFile.onnx"
    }
    $modelFile = Join-Path $modelDir $voiceFile
    if (-not (Test-Path -LiteralPath $modelFile)) {
        throw "TTS: voice model not found: $modelFile"
    }
    $configFile = "$modelFile.json"
    if (-not (Test-Path -LiteralPath $configFile)) {
        throw "TTS: voice config not found: $configFile"
    }
    return @{
        Exe = $exe
        Model = $modelFile
        Config = $configFile
    }
}

function Get-PiperServerProcesses {
    return @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -and ($_.CommandLine -match "piper_tts\.http_server") } |
        ForEach-Object { [pscustomobject]@{ Id = [int]$_.ProcessId } })
}

function Get-PiperPython {
    param([string]$Exe)
    if ($PiperPython) {
        $given = [System.IO.Path]::GetFullPath($PiperPython)
        if (-not (Test-Path -LiteralPath $given)) {
            throw "TTS: python not found: $given"
        }
        return $given
    }
    # pip installs piper.exe as a console script in <prefix>\Scripts, so the
    # interpreter is its grandparent.
    $candidate = Join-Path (Split-Path -Parent (Split-Path -Parent $Exe)) "python.exe"
    if (-not (Test-Path -LiteralPath $candidate)) {
        throw "TTS: cannot find the python that owns $Exe; pass -PiperPython or set BAR_PIPER_PYTHON"
    }
    return $candidate
}

function Test-TtsReady {
    if (-not (Get-PortOwner -Port $TtsPort)) { return $false }
    try {
        $resp = Invoke-WebRequest -Uri "$TtsRoot/health" -UseBasicParsing -TimeoutSec 3 -ErrorAction Stop
        return $resp.StatusCode -eq 200
    } catch {
        return $false
    }
}

function Show-TtsStatus {
    $paths = Get-PiperPaths
    if (-not $TtsBaseUrl) {
        Write-Host ("TTS: CLI mode (voice={0}, model={1}); set tts.local.base_url for a warm server" -f $PiperVoice, $paths.Model)
        return $true
    }
    $procs = @(Get-PiperServerProcesses)
    $pids = if ($procs.Count -gt 0) { ($procs | ForEach-Object { $_.Id }) -join "," } else { "none" }
    if (Test-TtsReady) {
        Write-Host ("TTS: ready (pid={0}, {1}, voice={2}, model={3})" -f $pids, $TtsRoot, $PiperVoice, $paths.Model)
        return $true
    }
    Write-Host ("TTS: down (pid={0}, {1})" -f $pids, $TtsRoot)
    return $false
}

function Stop-Tts {
    $stopped = 0
    foreach ($p in @(Get-PiperServerProcesses)) {
        Write-Host ("TTS: stopping server pid {0}" -f $p.Id)
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        $stopped++
    }
    foreach ($p in @(Get-Process -Name "piper", "piper-tts" -ErrorAction SilentlyContinue)) {
        Write-Host ("TTS: stopping lingering pid {0}" -f $p.Id)
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        $stopped++
    }
    if ($stopped -eq 0) {
        Write-Host "TTS: not running"
        return
    }
    Write-Host "TTS: stopped"
}

function Start-Tts {
    if (-not $TtsBaseUrl) { return Start-TtsCli }

    $paths = Get-PiperPaths
    $python = Get-PiperPython -Exe $paths.Exe

    $existing = @(Get-PiperServerProcesses)
    if ($existing.Count -gt 0) {
        if (Test-TtsReady) {
            Write-Host ("TTS: already running (pid={0}, {1})" -f $existing[0].Id, $TtsRoot)
            return
        }
        Write-Host "TTS: stale piper server process found, restarting"
        Stop-Tts
    }

    $owner = Get-PortOwner -Port $TtsPort
    if ($owner) {
        throw ("TTS: port {0} is already in use by pid {1}" -f $TtsPort, $owner)
    }

    New-Item -ItemType Directory -Path $LogDir -Force | Out-Null
    $serverArgs = @(
        (Quote-Arg "-m"), (Quote-Arg "piper_tts.http_server"),
        (Quote-Arg "--host"), (Quote-Arg $TtsHost),
        (Quote-Arg "--port"), (Quote-Arg ([string]$TtsPort)),
        (Quote-Arg "-m"), (Quote-Arg $paths.Model)
    )
    Write-Host ("TTS: starting piper server on {0} model={1}" -f $TtsRoot, $paths.Model)
    $oldBlas = $env:OPENBLAS_NUM_THREADS
    $oldOmp = $env:OMP_NUM_THREADS
    try {
        # Unpinned BLAS makes piper fail on long Russian text ("Memory allocation
        # still failed after 10 retries"), and the child inherits this environment.
        $env:OPENBLAS_NUM_THREADS = "1"
        $env:OMP_NUM_THREADS = "1"
        $proc = Start-Process -FilePath $python `
            -ArgumentList $serverArgs `
            -WorkingDirectory (Split-Path -Parent $paths.Model) `
            -WindowStyle Hidden `
            -RedirectStandardOutput $TtsOutLog `
            -RedirectStandardError $TtsErrLog `
            -PassThru
    } finally {
        if ($null -eq $oldBlas) { Remove-Item Env:OPENBLAS_NUM_THREADS -ErrorAction SilentlyContinue } else { $env:OPENBLAS_NUM_THREADS = $oldBlas }
        if ($null -eq $oldOmp) { Remove-Item Env:OMP_NUM_THREADS -ErrorAction SilentlyContinue } else { $env:OMP_NUM_THREADS = $oldOmp }
    }

    $deadline = (Get-Date).AddSeconds($StartupTimeoutSec)
    while ((Get-Date) -lt $deadline) {
        if ($proc.HasExited) {
            throw ("TTS: piper server exited with code {0}; see {1}" -f $proc.ExitCode, $TtsErrLog)
        }
        if (Test-TtsReady) {
            Write-Host ("TTS: ready (pid={0}, {1}, voice={2})" -f $proc.Id, $TtsRoot, $PiperVoice)
            return
        }
        Start-Sleep -Milliseconds 400
    }

    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    throw ("TTS: piper server not healthy on {0} after {1}s" -f $TtsRoot, $StartupTimeoutSec)
}

function Start-TtsCli {
    $paths = Get-PiperPaths
    $tmpBase = Join-Path ([System.IO.Path]::GetTempPath()) ("bar-tts-check-{0}" -f [guid]::NewGuid().ToString("N"))
    $txt = "$tmpBase.txt"
    $wav = "$tmpBase.wav"
    $oldBlas = $env:OPENBLAS_NUM_THREADS
    $oldOmp = $env:OMP_NUM_THREADS
    $oldEap = $ErrorActionPreference
    try {
        [System.IO.File]::WriteAllText($txt, "Проверка озвучки.`n", (New-Object System.Text.UTF8Encoding($false)))
        $env:OPENBLAS_NUM_THREADS = "1"
        $env:OMP_NUM_THREADS = "1"
        $ErrorActionPreference = "Continue"
        $out = & $paths.Exe --model $paths.Model --input_file $txt --output_file $wav 2>&1
        $code = $LASTEXITCODE
        $ErrorActionPreference = $oldEap
        if ($code -ne 0) {
            throw ("TTS: piper exited with code {0}: {1}" -f $code, (($out | Out-String).Trim()))
        }
        if (-not (Test-Path -LiteralPath $wav)) {
            throw "TTS: piper produced no WAV output"
        }
        $size = (Get-Item -LiteralPath $wav).Length
        if ($size -le 44) {
            throw ("TTS: piper produced an empty WAV ({0} bytes)" -f $size)
        }
        Write-Host ("TTS: ready (piper CLI, voice={0}, self-test {1} bytes)" -f $PiperVoice, $size)
    } finally {
        $ErrorActionPreference = $oldEap
        if ($null -eq $oldBlas) { Remove-Item Env:OPENBLAS_NUM_THREADS -ErrorAction SilentlyContinue } else { $env:OPENBLAS_NUM_THREADS = $oldBlas }
        if ($null -eq $oldOmp) { Remove-Item Env:OMP_NUM_THREADS -ErrorAction SilentlyContinue } else { $env:OMP_NUM_THREADS = $oldOmp }
        foreach ($f in @($txt, $wav)) {
            if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue }
        }
    }
}

# --- Main ---

try {
    $ok = $true
    switch ($Action) {
        "status" {
            if ($Component -eq "all" -or $Component -eq "stt") {
                if (-not (Show-SttStatus)) { $ok = $false }
            }
            if ($Component -eq "all" -or $Component -eq "tts") {
                if (-not (Show-TtsStatus)) { $ok = $false }
            }
        }
        "stop" {
            if ($Component -eq "all" -or $Component -eq "stt") { Stop-Stt }
            if ($Component -eq "all" -or $Component -eq "tts") { Stop-Tts }
        }
        "start" {
            if ($Component -eq "all" -or $Component -eq "stt") { Start-Stt }
            if ($Component -eq "all" -or $Component -eq "tts") { Start-Tts }
        }
        "restart" {
            if ($Component -eq "all" -or $Component -eq "stt") {
                Stop-Stt
                Start-Stt
            }
            if ($Component -eq "all" -or $Component -eq "tts") {
                Stop-Tts
                Start-Tts
            }
        }
    }
    if ($ok) { exit 0 } else { exit 1 }
} catch {
    Write-Host ("ERROR: {0}" -f $_.Exception.Message) -ForegroundColor Red
    exit 1
}
