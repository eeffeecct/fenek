# Prepares the tinyasr folder: the source of the TinyASR library and the four models the program needs.
# Does nothing if everything is already in place.
# -Language adds the model of another language, for example "fr-de"; the program does it itself.
# -Notes adds the neural network that writes notes and the program that runs it, 2.8 GB.
param([string]$Language, [switch]$Notes)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$url = 'https://github.com/dkaraush/tinyasr.git'
# The version the program was tested with.
$commit = '39021c5372df3d311c9968583c60331e03ab097b'
$models = 'en-ru-uk.tzf', 'silero_vad.onnx', 'tinylid.bin', 'tinypar.tpar'

$lib = Join-Path $PSScriptRoot 'tinyasr'

function Invoke-Git {
    & git -C $lib @args
    if ($LASTEXITCODE -ne 0) { throw "git $($args[0]): error $LASTEXITCODE" }
}

if (-not (Test-Path (Join-Path $lib 'Cargo.toml'))) {
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
        throw 'git not found, it is needed to download the model: https://git-scm.com'
    }
    Write-Host 'Downloading TinyASR with the model for Russian and English, about 40 MB...'
    New-Item -ItemType Directory -Force $lib | Out-Null
    Invoke-Git init --quiet
    # The whole repository takes more than three gigabytes, so only the needed files are fetched.
    Invoke-Git config remote.origin.url $url
    Invoke-Git config remote.origin.promisor true
    Invoke-Git config remote.origin.partialclonefilter blob:none
    $files = @('/Cargo.toml', '/LICENSE', '/README.md', '/src/', '/include/') + ($models | ForEach-Object { "/models/$_.gz" })
    Invoke-Git sparse-checkout set --no-cone @files
    Invoke-Git fetch --quiet --depth 1 --filter=blob:none origin $commit
    Invoke-Git -c advice.detachedHead=false checkout --quiet FETCH_HEAD
}

if ($Language) {
    $models += "$Language.tzf"
    if (-not (Test-Path (Join-Path $lib "models\$Language.tzf*"))) {
        Write-Host "Downloading the model $Language, about 35 MB..."
        Invoke-Git sparse-checkout add "/models/$Language.tzf.gz"
    }
}

foreach ($name in $models) {
    $to = Join-Path $lib "models\$name"
    if (Test-Path $to) { continue }
    Write-Host "Unpacking $name"
    # Through a temporary file: interrupted unpacking must not leave half a model behind.
    $part = "$to.part"
    $in = [IO.File]::OpenRead("$to.gz")
    try {
        $gz = New-Object IO.Compression.GZipStream($in, [IO.Compression.CompressionMode]::Decompress)
        $out = [IO.File]::Create($part)
        try { $gz.CopyTo($out) } finally { $out.Dispose(); $gz.Dispose() }
    } finally { $in.Dispose() }
    Move-Item $part $to
}

# Downloads a file, continuing after a break, and checks that it is the right one.
function Get-CheckedFile($From, $To, $Sha256) {
    $part = "$To.part"
    if (-not (Test-Path $part) -or (Get-FileHash $part).Hash -ne $Sha256) {
        & curl.exe -fL --retry 5 -C - -o $part $From
        if ($LASTEXITCODE -ne 0) { throw "Could not download $From (curl error $LASTEXITCODE), run the command again to continue" }
        if ((Get-FileHash $part).Hash -ne $Sha256) {
            Remove-Item $part
            throw "$From was damaged on the way, run the command again"
        }
    }
    Move-Item $part $To
}

if ($Notes) {
    $llm = Join-Path $PSScriptRoot 'llm'
    New-Item -ItemType Directory -Force $llm, "$llm\model" | Out-Null
    if (-not (Test-Path "$llm\llama\llama-server.exe")) {
        Write-Host 'Downloading llama.cpp, 28 MB...'
        Get-CheckedFile 'https://github.com/ggml-org/llama.cpp/releases/download/b13805/llama-b13805-bin-win-cpu-x64.zip' `
            "$llm\llama.zip" 'af28a189f4e95251f042aae6cca8a7574164f8bab1f3884db5403ef808d5a1fd'
        Expand-Archive "$llm\llama.zip" "$llm\llama" -Force
        Remove-Item "$llm\llama.zip"
    }
    # Any other model in this folder will do too.
    if (-not (Test-Path "$llm\model\*.gguf")) {
        Write-Host 'Downloading Qwen3.5 4B, 2.7 GB...'
        Get-CheckedFile 'https://huggingface.co/unsloth/Qwen3.5-4B-GGUF/resolve/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf' `
            "$llm\model\Qwen3.5-4B-Q4_K_M.gguf" '00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4'
    }
    Write-Host 'Notes are ready to use.'
}
