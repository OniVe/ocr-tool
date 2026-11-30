#requires -Version 5.1
<#
.SYNOPSIS
  Download the pinned llama.cpp b12535 builds and PDFium 8165 into runtime/<target>/.

.DESCRIPTION
  Layout produced:
    runtime/<target>/llama-vulkan/   (GPU; llama-metal on macOS)
    runtime/<target>/llama-cpu/
    runtime/<target>/pdfium/{bin,lib}/
  The model weights are NOT downloaded here; use `ocr-tool models download`.
#>
[CmdletBinding()]
param(
    [ValidateSet("auto", "windows-x64", "linux-x64", "macos-arm64", "macos-x64")]
    [string]$Target = "auto",
    [string]$OutDir = "",
    [switch]$SkipLlama,
    [switch]$SkipPdfium
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$LlamaVersion = "b12535"
$PdfiumTag = "chromium/8165"
$Root = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $Root "runtime" }

# SHA-256 and size pins for every input archive. Keep in sync with
# crates/ocr-app/src/runtime.rs; the same table is enforced by
# scripts/fetch-runtime.sh.
$Pins = @{
    "https://github.com/ggml-org/llama.cpp/releases/download/b12535/llama-b12535-bin-win-vulkan-x64.zip" = @{ Sha256 = "2bb0ca4bc24f3d5442891ddf310cd6372c1591cfea1cbb08952f08a7f705c803"; Size = 39456320 }
    "https://github.com/ggml-org/llama.cpp/releases/download/b12535/llama-b12535-bin-win-cpu-x64.zip" = @{ Sha256 = "595522a63267853c71460c0d5f021d44a0642852f28e65532ddaab65c584aab1"; Size = 25696689 }
    "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8165/pdfium-win-x64.tgz" = @{ Sha256 = "ca7338ae7779b8b1b82f4580305c4d762d214f8df1d54b47647fe3cc75989ded"; Size = 4043420 }
    "https://github.com/ggml-org/llama.cpp/releases/download/b12535/llama-b12535-bin-ubuntu-vulkan-x64.tar.gz" = @{ Sha256 = "35da5b8e8dad996ed0d7c423188a72eaf71511231487d7b1e94e7319900d7cc2"; Size = 37487740 }
    "https://github.com/ggml-org/llama.cpp/releases/download/b12535/llama-b12535-bin-ubuntu-x64.tar.gz" = @{ Sha256 = "5cc6b603996adfe38108d3c76e37308736b034c959ca1c0353cd82af8db305d5"; Size = 23899232 }
    "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8165/pdfium-linux-x64.tgz" = @{ Sha256 = "ba7865e16c0271daab75256790be06c26272190afe6e2a70eae0bb39bb99089c"; Size = 3951977 }
    "https://github.com/ggml-org/llama.cpp/releases/download/b12535/llama-b12535-bin-macos-arm64.tar.gz" = @{ Sha256 = "3486ab83d0e561e1771b1eafc6719804d89fb74e81c47aab7c1a418c96e6b532"; Size = 17335652 }
    "https://github.com/ggml-org/llama.cpp/releases/download/b12535/llama-b12535-bin-macos-x64.tar.gz" = @{ Sha256 = "f2a73ce33821adec95fb123d2ac8776ac0f70fab47c64bb1a84ccdcf4f96cd67"; Size = 13109389 }
    "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8165/pdfium-mac-univ.tgz" = @{ Sha256 = "80d88c4bec1876e04448523b76d1a70ece00bbc33e15301419d4fb9d2f8cc895"; Size = 7394247 }
}

function Resolve-Target {
    param([string]$Requested)
    if ($Requested -ne "auto") { return $Requested }
    $isWindows = $true
    if (Get-Variable -Name IsWindows -ErrorAction SilentlyContinue) { $isWindows = $IsWindows }
    $isMac = $false
    if (Get-Variable -Name IsMacOS -ErrorAction SilentlyContinue) { $isMac = $IsMacOS }
    $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
    if ($isWindows) { return "windows-x64" }
    if ($isMac) {
        if ($arch -match "arm") { return "macos-arm64" }
        return "macos-x64"
    }
    return "linux-x64"
}

function Get-RuntimeSpec {
    param([string]$Name)
    $llamaBase = "https://github.com/ggml-org/llama.cpp/releases/download/$LlamaVersion"
    $pdfiumBase = "https://github.com/bblanchon/pdfium-binaries/releases/download/$PdfiumTag"
    switch ($Name) {
        "windows-x64" {
            return @{
                LlamaGpu = "$llamaBase/llama-$LlamaVersion-bin-win-vulkan-x64.zip"
                LlamaCpu = "$llamaBase/llama-$LlamaVersion-bin-win-cpu-x64.zip"
                Pdfium = "$pdfiumBase/pdfium-win-x64.tgz"
                Exe = "llama-server.exe"
            }
        }
        "linux-x64" {
            return @{
                LlamaGpu = "$llamaBase/llama-$LlamaVersion-bin-ubuntu-vulkan-x64.tar.gz"
                LlamaCpu = "$llamaBase/llama-$LlamaVersion-bin-ubuntu-x64.tar.gz"
                Pdfium = "$pdfiumBase/pdfium-linux-x64.tgz"
                Exe = "llama-server"
            }
        }
        "macos-arm64" {
            return @{
                LlamaGpu = "$llamaBase/llama-$LlamaVersion-bin-macos-arm64.tar.gz"
                LlamaCpu = "$llamaBase/llama-$LlamaVersion-bin-macos-arm64.tar.gz"
                Pdfium = "$pdfiumBase/pdfium-mac-univ.tgz"
                Exe = "llama-server"
            }
        }
        "macos-x64" {
            return @{
                LlamaGpu = "$llamaBase/llama-$LlamaVersion-bin-macos-x64.tar.gz"
                LlamaCpu = "$llamaBase/llama-$LlamaVersion-bin-macos-x64.tar.gz"
                Pdfium = "$pdfiumBase/pdfium-mac-univ.tgz"
                Exe = "llama-server"
            }
        }
        default { throw "Unsupported target: $Name" }
    }
}

function Invoke-Download {
    param([string]$Url, [string]$Destination)
    Write-Host "  downloading $Url"
    Invoke-WebRequest -Uri $Url -OutFile $Destination -UseBasicParsing
}

# Verify a cached or freshly downloaded archive against the pinned size and
# SHA-256 before it is unpacked. A mismatch deletes the file and stops the
# script: the runtime never ships an archive that is not byte-for-byte pinned.
function Assert-PinnedArchive {
    param([string]$Path, [string]$Url)
    $pin = $Pins[$Url]
    if (-not $pin) { throw "no pinned checksum for runtime archive $Url" }
    $item = Get-Item -LiteralPath $Path
    if ($item.Length -ne $pin.Size) {
        Remove-Item -LiteralPath $Path -Force
        throw "runtime archive $Path has size $($item.Length), expected $($pin.Size) (pinned in crates/ocr-app/src/runtime.rs); deleted it"
    }
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $pin.Sha256) {
        Remove-Item -LiteralPath $Path -Force
        throw "runtime archive $Path has SHA-256 $actual, expected $($pin.Sha256) (pinned in crates/ocr-app/src/runtime.rs); deleted it"
    }
    Write-Host "  verified $(Split-Path -Leaf $Path)"
}

function Expand-Package {
    param([string]$Archive, [string]$Destination)
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    if ($Archive.EndsWith(".zip")) {
        Expand-Archive -LiteralPath $Archive -DestinationPath $Destination -Force
    } else {
        # Prefer the Windows system bsdtar: a MSYS/Git-Bash tar earlier in PATH
        # misreads drive-letter paths ("E:\...") as remote hosts.
        $systemTar = $null
        if ($env:SystemRoot) { $systemTar = Join-Path $env:SystemRoot "System32\tar.exe" }
        if ($systemTar -and (Test-Path $systemTar)) {
            & $systemTar -xzf $Archive -C $Destination
        } else {
            & tar -xzf $Archive -C $Destination
        }
        if ($LASTEXITCODE -ne 0) { throw "tar failed for $Archive" }
    }
}

$target = Resolve-Target $Target
$spec = Get-RuntimeSpec $target
$targetDir = Join-Path $OutDir $target
$cache = Join-Path $Root ".tmp/runtime-download"
New-Item -ItemType Directory -Force -Path $targetDir, $cache | Out-Null

Write-Host "ocr-tool runtime: $target -> $targetDir"

if (-not $SkipLlama) {
    $gpuZip = Join-Path $cache ([IO.Path]::GetFileName($spec.LlamaGpu))
    $cpuZip = Join-Path $cache ([IO.Path]::GetFileName($spec.LlamaCpu))
    if (-not (Test-Path $gpuZip)) { Invoke-Download $spec.LlamaGpu $gpuZip }
    if (-not (Test-Path $cpuZip)) { Invoke-Download $spec.LlamaCpu $cpuZip }
    Assert-PinnedArchive $gpuZip $spec.LlamaGpu
    if ($spec.LlamaCpu -ne $spec.LlamaGpu) {
        Assert-PinnedArchive $cpuZip $spec.LlamaCpu
    }

    $gpuDir = Join-Path $targetDir "llama-vulkan"
    $cpuDir = Join-Path $targetDir "llama-cpu"
    Write-Host "  extracting Vulkan/Metal build"
    Expand-Package $gpuZip $gpuDir
    Write-Host "  extracting CPU build"
    if ($spec.LlamaGpu -eq $spec.LlamaCpu) {
        New-Item -ItemType Directory -Force -Path $cpuDir | Out-Null
        Copy-Item -Recurse -Force (Join-Path $gpuDir "*") $cpuDir
    } else {
        Expand-Package $cpuZip $cpuDir
    }
    foreach ($dir in @($gpuDir, $cpuDir)) {
        $exe = Join-Path $dir $spec.Exe
        if (-not (Test-Path $exe)) { throw "llama-server not found after extraction: $exe" }
        if (-not $IsWindows -and (Get-Variable -Name IsWindows -ErrorAction SilentlyContinue)) {
            & chmod +x $exe
        }
    }
}

if (-not $SkipPdfium) {
    $pdfiumArchive = Join-Path $cache ([IO.Path]::GetFileName($spec.Pdfium))
    if (-not (Test-Path $pdfiumArchive)) { Invoke-Download $spec.Pdfium $pdfiumArchive }
    Assert-PinnedArchive $pdfiumArchive $spec.Pdfium
    $pdfiumDir = Join-Path $targetDir "pdfium"
    Write-Host "  extracting PDFium"
    Expand-Package $pdfiumArchive $pdfiumDir
    $lib = @(
        (Join-Path $pdfiumDir "bin/pdfium.dll"),
        (Join-Path $pdfiumDir "lib/libpdfium.so"),
        (Join-Path $pdfiumDir "lib/libpdfium.dylib")
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $lib) { throw "PDFium library not found under $pdfiumDir" }
    Write-Host "  PDFium: $lib"
}

Write-Host "Runtime ready: $targetDir"
