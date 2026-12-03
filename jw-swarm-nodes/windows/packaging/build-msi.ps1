<#
.SYNOPSIS
    Publishes the JW Swarm Node tray app and builds the MSI installer.

.DESCRIPTION
    Must run on Windows with the .NET 10 SDK. The WiX v6 SDK is restored from
    NuGet by the .wixproj, so no global WiX install is needed. Produces:
      packaging/bin/<Configuration>/JwSwarmNode-<Version>.msi

    The app is published self-contained, so end users do not need to install
    the .NET runtime.

.EXAMPLE
    pwsh ./build-msi.ps1 -Version 0.2.0
#>
param(
    [string]$Configuration = "Release",
    [string]$Runtime = "win-x64",
    # Accepts a git tag such as "nodes-v0.2.0" as well as "0.2.0".
    [string]$Version = "0.1.0",
    # llama.cpp GPU backend bundled with the app: Vulkan (default, any GPU
    # vendor) or Cuda12 (NVIDIA; needs the CUDA 12 runtime installed).
    [ValidateSet("Vulkan", "Cuda12")]
    [string]$GpuBackend = "Vulkan"
)

$ErrorActionPreference = "Stop"
$Version = $Version -replace '^nodes-v', '' -replace '^v', ''
if ($Version -notmatch '^\d+\.\d+\.\d+$') {
    throw "Version must look like 1.2.3 (got '$Version')"
}

$root = Split-Path -Parent $PSScriptRoot
$publishDir = Join-Path $PSScriptRoot "publish"
$appProject = Join-Path $root "src/JwSwarmNode.App/JwSwarmNode.App.csproj"

function Invoke-Checked {
    param([scriptblock]$Command)
    & $Command
    if ($LASTEXITCODE -ne 0) { throw "command failed with exit code $LASTEXITCODE" }
}

Write-Host "==> Publishing tray app ($Configuration / $Runtime / $Version / $GpuBackend)"
if (Test-Path $publishDir) { Remove-Item -Recurse -Force $publishDir }
Invoke-Checked {
    dotnet publish $appProject `
        -c $Configuration `
        -r $Runtime `
        --self-contained true `
        -p:PublishSingleFile=false `
        -p:Version=$Version `
        -p:LlamaGpuBackend=$GpuBackend `
        -o $publishDir
}

Write-Host "==> Building MSI with WiX"
$wixproj = Join-Path $PSScriptRoot "JwSwarmNode.Installer.wixproj"
Invoke-Checked {
    dotnet build $wixproj `
        -c $Configuration `
        -p:InstallerPublishDir=$publishDir `
        -p:ProductVersion=$Version
}

$msi = Get-ChildItem -Path (Join-Path $PSScriptRoot "bin") -Recurse -Filter *.msi | Select-Object -First 1
if (-not $msi) { throw "no .msi produced" }
$suffix = if ($GpuBackend -eq "Vulkan") { "" } else { "-" + $GpuBackend.ToLowerInvariant() }
$target = Join-Path $msi.DirectoryName "JwSwarmNode-$Version$suffix.msi"
Move-Item -Force $msi.FullName $target
Write-Host "==> Done: $target"
