# Install/update local LLM (llama.cpp server + GGUF model) and TTS (piper-tts + voice).
# Target paths come from config.yaml (llm.server.*, tts.local.*) or explicit parameters.
param(
    [ValidateSet("all", "llm", "tts")]
    [string]$Component = "all",

    [string]$ConfigPath = "",
    [switch]$Force,

    # llama.cpp Windows build: vulkan or cpu.
    [string]$Backend = "",

    # llama.cpp release tag, e.g. b10470 (tested default) or a newer bNNNNN tag.
    [string]$LlamaBuild = "",

    [string]$ModelUrl = "",
    [string]$VoiceUrl = "",
    [string]$VoiceConfigUrl = "",

    # Optional overrides when config.yaml has no local install paths yet.
    [string]$LlamaDir = "",
    [string]$ModelPath = "",
    [string]$PiperModelDir = "",
    [string]$PiperVoice = "",
    [string]$PythonExe = ""
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
if (-not $ConfigPath) {
    $ConfigPath = Join-Path $Root "config.yaml"
}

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
    if ($Section -and $Key) {
        $cfgValue = Get-ConfigValue -Section $Section -Key $Key
        if ($cfgValue) { return $cfgValue }
    }
    return $Default
}

function Resolve-FullPath {
    param([string]$Path)
    if ([System.IO.Path]::IsPathRooted($Path)) {
        return [System.IO.Path]::GetFullPath($Path)
    }
    return [System.IO.Path]::GetFullPath((Join-Path $Root $Path))
}

function Get-UrlFileName {
    param([string]$Url)
    $uri = [Uri]$Url
    return [System.IO.Path]::GetFileName($uri.AbsolutePath)
}

function Invoke-Download {
    param(
        [string]$Url,
        [string]$Destination,
        [string]$Label
    )
    $curl = Get-Command "curl.exe" -ErrorAction SilentlyContinue
    if (-not $curl) {
        throw "curl.exe not found in PATH; install Windows curl or curl for Windows"
    }
    $dir = Split-Path -Parent $Destination
    if ($dir -and -not (Test-Path -LiteralPath $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    $part = "$Destination.part"
    Write-Host ("{0}: downloading" -f $Label)
    Write-Host ("  {0}" -f $Url)
    $usedResume = $false
    if ((Test-Path -LiteralPath $part) -and ((Get-Item -LiteralPath $part).Length -gt 0)) {
        $usedResume = $true
    }

    function Invoke-CurlPart {
        param([bool]$Resume)
        $curlArgs = @("-fL", "--retry", "3", "--retry-delay", "2", "--connect-timeout", "20", "-o", $part)
        if ($Resume) { $curlArgs += @("-C", "-") }
        $curlArgs += $Url
        $oldEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            & curl.exe @curlArgs
            return $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $oldEap
        }
    }

    $code = Invoke-CurlPart -Resume $usedResume
    if ($code -ne 0 -and $usedResume) {
        Write-Host ("{0}: resume failed, retrying from scratch" -f $Label)
        if (Test-Path -LiteralPath $part) { Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue }
        $code = Invoke-CurlPart -Resume $false
    }
    if ($code -ne 0) {
        throw ("{0}: download failed (curl exit {1}): {2}" -f $Label, $code, $Url)
    }
    if (-not (Test-Path -LiteralPath $part)) {
        throw ("{0}: download produced no file: {1}" -f $Label, $Url)
    }
    $size = (Get-Item -LiteralPath $part).Length
    if ($size -le 0) {
        throw ("{0}: downloaded file is empty: {1}" -f $Label, $Url)
    }
    Move-Item -LiteralPath $part -Destination $Destination -Force
    Write-Host ("{0}: downloaded {1:N0} bytes -> {2}" -f $Label, $size, $Destination)
}

# --- LLM install ---

function Install-Llm {
    $backend = Resolve-Setting -Value $Backend -EnvName "BAR_LLAMA_BACKEND" -Section "" -Key "" -Default "vulkan"
    if ($backend -notin @("vulkan", "cpu")) {
        throw ("LLM: unsupported backend '{0}' (use vulkan or cpu)" -f $backend)
    }
    $build = Resolve-Setting -Value $LlamaBuild -EnvName "BAR_LLAMA_BUILD" -Section "" -Key "" -Default "b10470"
    $modelUrl = Resolve-Setting -Value $ModelUrl -EnvName "BAR_LLM_MODEL_URL" -Section "" -Key "" `
        -Default "https://huggingface.co/lmstudio-community/Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen3-4B-Instruct-2507-Q4_K_M.gguf"

    $cfgLlamaServer = Get-ConfigValue -Section "llm" -Key "binary_path"
    $cfgModelPath = Get-ConfigValue -Section "llm" -Key "model_path"

    $llamaDirValue = $LlamaDir
    if (-not $llamaDirValue -and $cfgLlamaServer) {
        $llamaDirValue = Split-Path -Parent (Resolve-FullPath $cfgLlamaServer)
    }
    if (-not $llamaDirValue) {
        throw "LLM: set llm.server.binary_path in config.yaml (or pass -LlamaDir)"
    }
    $llamaDirFull = Resolve-FullPath $llamaDirValue
    $llamaServerExe = Join-Path $llamaDirFull "llama-server.exe"

    $modelPathValue = $ModelPath
    if (-not $modelPathValue) {
        $modelPathValue = $cfgModelPath
    }
    if (-not $modelPathValue) {
        $modelPathValue = Join-Path $llamaDirFull (Get-UrlFileName $modelUrl)
    }
    $modelPathFull = Resolve-FullPath $modelPathValue

    $needBinaries = $Force -or -not (Test-Path -LiteralPath $llamaServerExe)
    $needModel = $Force -or -not (Test-Path -LiteralPath $modelPathFull)

    if (-not $needBinaries -and -not $needModel) {
        Write-Host ("LLM: already installed (server={0}, model={1}; use -Force to reinstall)" -f $llamaServerExe, $modelPathFull)
        return
    }

    if ($needBinaries) {
        if ($Force) {
            $running = @(Get-Process -Name "llama-server" -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -and ([System.IO.Path]::GetFullPath($_.Path) -ieq $llamaServerExe) })
            foreach ($proc in $running) {
                Write-Host ("LLM: stopping running server pid {0}" -f $proc.Id)
                Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            }
            if ($running.Count -gt 0) {
                Start-Sleep -Milliseconds 500
            }
        }

        $zipName = "llama-{0}-bin-win-{1}-x64.zip" -f $build, $backend
        $zipUrl = "https://github.com/ggml-org/llama.cpp/releases/download/{0}/{1}" -f $build, $zipName
        $zipPath = Join-Path ([System.IO.Path]::GetTempPath()) $zipName
        if ($Force -and (Test-Path -LiteralPath $zipPath)) {
            Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
        }
        Invoke-Download -Url $zipUrl -Destination $zipPath -Label ("LLM binaries ({0}, {1})" -f $build, $backend)

        New-Item -ItemType Directory -Path $llamaDirFull -Force | Out-Null
        Write-Host ("LLM: extracting to {0}" -f $llamaDirFull)
        try {
            Expand-Archive -LiteralPath $zipPath -DestinationPath $llamaDirFull -Force
        } finally {
            Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
        }
        if (-not (Test-Path -LiteralPath $llamaServerExe)) {
            throw ("LLM: llama-server.exe not found after extraction: {0}" -f $llamaServerExe)
        }
        Write-Host ("LLM: server installed: {0}" -f $llamaServerExe)
    } else {
        Write-Host ("LLM: server already present: {0}" -f $llamaServerExe)
    }

    if ($needModel) {
        Invoke-Download -Url $modelUrl -Destination $modelPathFull -Label "LLM model"
    } else {
        Write-Host ("LLM: model already present: {0}" -f $modelPathFull)
    }

    if ($needBinaries -or $needModel) {
        Write-Host ("LLM: installed (server={0}, model={1}; backend={2}, build={3})" -f $llamaServerExe, $modelPathFull, $backend, $build)
    }
}

# --- TTS install ---

function Get-PiperVoiceUrls {
    param([string]$Voice)
    $pattern = '^([a-z]{2,3})_([A-Z]{2})-(.+)-(x_low|low|medium|high)$'
    if ($Voice -notmatch $pattern) {
        throw ("TTS: cannot derive voice URL from '{0}' (expected e.g. ru_RU-ruslan-medium); pass -VoiceUrl and -VoiceConfigUrl" -f $Voice)
    }
    $lang = $Matches[1]
    $locale = "{0}_{1}" -f $Matches[1], $Matches[2]
    $name = $Matches[3]
    $quality = $Matches[4]
    $base = "https://huggingface.co/rhasspy/piper-voices/resolve/main/{0}/{1}/{2}/{3}/{4}" -f $lang, $locale, $name, $quality, $Voice
    return @{
        Onnx = "$base.onnx"
        Config = "$base.onnx.json"
    }
}

function Install-Tts {
    $modelDirValue = Resolve-Setting -Value $PiperModelDir -EnvName "BAR_PIPER_MODEL_DIR" -Section "tts" -Key "model_dir"
    if (-not $modelDirValue) {
        throw "TTS: set tts.local.model_dir in config.yaml or pass -PiperModelDir"
    }
    $voice = Resolve-Setting -Value $PiperVoice -EnvName "BAR_PIPER_VOICE" -Section "tts" -Key "voice"
    if (-not $voice) {
        throw "TTS: set tts.local.voice in config.yaml or pass -PiperVoice"
    }
    $modelDirFull = Resolve-FullPath $modelDirValue
    $voiceFile = $voice
    if (-not $voiceFile.EndsWith(".onnx", [System.StringComparison]::OrdinalIgnoreCase)) {
        $voiceFile = "$voiceFile.onnx"
    }
    $voiceBaseName = [System.IO.Path]::GetFileNameWithoutExtension($voiceFile)
    $onnxPath = Join-Path $modelDirFull $voiceFile
    $voiceConfigPath = "$onnxPath.json"
    $voiceUrls = $null

    $onnxOk = (Test-Path -LiteralPath $onnxPath) -and ((Get-Item -LiteralPath $onnxPath).Length -gt 0)
    $configOk = (Test-Path -LiteralPath $voiceConfigPath) -and ((Get-Item -LiteralPath $voiceConfigPath).Length -gt 0)
    $cfgPiper = Resolve-Setting -Value "" -EnvName "BAR_PIPER_EXE" -Section "tts" -Key "binary_path"
    $piperOk = $false
    if ($cfgPiper) {
        $cfgPiperFull = Resolve-FullPath $cfgPiper
        $piperOk = Test-Path -LiteralPath $cfgPiperFull
    }

    if (-not $Force -and $piperOk -and $onnxOk -and $configOk) {
        Write-Host ("TTS: already installed (piper={0}, voice={1}, model={2}; use -Force to reinstall)" -f $cfgPiperFull, $voice, $onnxPath)
        return
    }

    if ($Force -or -not $piperOk) {
        $py = Resolve-Setting -Value $PythonExe -EnvName "BAR_PYTHON" -Section "" -Key "" -Default "python"
        $cmd = Get-Command $py -ErrorAction SilentlyContinue
        if (-not $cmd) {
            throw ("TTS: python not found ('{0}'); install Python 3.10+ or pass -PythonExe" -f $py)
        }
        Write-Host ("TTS: installing piper-tts with {0}" -f $cmd.Source)
        $oldEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            & $cmd.Source -m pip --version | Out-Host
            if ($LASTEXITCODE -ne 0) {
                throw ("TTS: pip is not available for {0}" -f $cmd.Source)
            }
            & $cmd.Source -m pip install --upgrade piper-tts
            $pipCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $oldEap
            if ($LASTEXITCODE -ne 0) {
                $ErrorActionPreference = "Continue"
            }
        }
        if ($pipCode -ne 0) {
            throw ("TTS: pip install piper-tts failed with exit code {0}" -f $pipCode)
        }
        $installedPiper = (& $cmd.Source -c "import sysconfig, os; print(os.path.join(sysconfig.get_path('scripts'), 'piper.exe'))" 2>$null | Select-Object -Last 1)
        if (-not $installedPiper) {
            throw "TTS: piper.exe not found after pip install (check Python Scripts directory)"
        }
        $installedPiper = $installedPiper.Trim()
        if (-not (Test-Path -LiteralPath $installedPiper)) {
            throw ("TTS: piper.exe not found after pip install: {0}" -f $installedPiper)
        }
        Write-Host ("TTS: piper installed: {0}" -f $installedPiper)
        if (-not $cfgPiper) {
            Write-Host ("TTS: set tts.local.binary_path in config.yaml to {0}" -f $installedPiper)
        } elseif ([System.IO.Path]::GetFullPath((Resolve-FullPath $cfgPiper)) -ine [System.IO.Path]::GetFullPath($installedPiper)) {
            Write-Host ("TTS: NOTE config.yaml tts.local.binary_path is {0}, piper installed at {1}" -f $cfgPiper, $installedPiper)
        }
    } else {
        Write-Host ("TTS: piper already present: {0}" -f $cfgPiperFull)
    }

    if ($Force -or -not $onnxOk -or -not $configOk) {
        if ($VoiceUrl -or $VoiceConfigUrl) {
            if (-not $VoiceUrl -or -not $VoiceConfigUrl) {
                throw "TTS: pass both -VoiceUrl and -VoiceConfigUrl, or neither"
            }
            $voiceUrls = @{ Onnx = $VoiceUrl; Config = $VoiceConfigUrl }
        } else {
            $voiceUrls = Get-PiperVoiceUrls -Voice $voiceBaseName
        }
        New-Item -ItemType Directory -Path $modelDirFull -Force | Out-Null
        if ($Force -or -not $onnxOk) {
            Invoke-Download -Url $voiceUrls.Onnx -Destination $onnxPath -Label ("TTS voice {0}" -f $voiceBaseName)
        } else {
            Write-Host ("TTS: voice model already present: {0}" -f $onnxPath)
        }
        if ($Force -or -not $configOk) {
            Invoke-Download -Url $voiceUrls.Config -Destination $voiceConfigPath -Label ("TTS voice config {0}" -f $voiceBaseName)
        } else {
            Write-Host ("TTS: voice config already present: {0}" -f $voiceConfigPath)
        }
    } else {
        Write-Host ("TTS: voice already present: {0}" -f $onnxPath)
    }

    Write-Host ("TTS: installed (voice={0}, model={1})" -f $voice, $onnxPath)
}

# --- Main ---

try {
    if ($Component -eq "all" -or $Component -eq "llm") {
        Install-Llm
    }
    if ($Component -eq "all" -or $Component -eq "tts") {
        Install-Tts
    }
    Write-Host "Done. Start/restart: powershell -ExecutionPolicy Bypass -File scripts\restart-ai.ps1"
    exit 0
} catch {
    Write-Host ("ERROR: {0}" -f $_.Exception.Message) -ForegroundColor Red
    exit 1
}
