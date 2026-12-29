# Prepares the tinyasr folder: the source of the TinyASR library and the four models the program needs.
# Does nothing if everything is already in place.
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
    Write-Host 'Downloading TinyASR with the models for Russian, English and Ukrainian, about 40 MB...'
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
