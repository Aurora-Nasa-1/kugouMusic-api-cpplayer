#Requires -Version 7.0
[CmdletBinding()]
param(
    [string]$KmpRoot = (Join-Path $PSScriptRoot '../../CPPlayer-KMP'),
    [string]$Changelog = '新增矢量 SVG 插件图标（assets/icon.svg），支持宿主背景动态取色（var(--cp-primary) / var(--cp-on-primary)）。',
    [string]$AssetsDirectory,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$publisher = Join-Path $KmpRoot 'scripts/publish-plugin.mjs'
if (!(Test-Path -LiteralPath $publisher -PathType Leaf)) {
    throw 'Pass -KmpRoot pointing to a CPPlayer-KMP checkout that contains scripts/publish-plugin.mjs.'
}
$publisher = (Resolve-Path -LiteralPath $publisher).Path
$providerRepo = 'Aurora-Nasa-1/kugouMusic-api-cpplayer'
$catalogRepo = 'Aurora-Nasa-1/CPPlayer-Plugins-KMP'
$providerRemote = "https://github.com/$providerRepo.git"
$manifest = Get-Content -LiteralPath (Join-Path $source 'packaging/manifest.json') -Raw | ConvertFrom-Json
$version = [string]$manifest.version
if ($version -notmatch '^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$') {
    throw "Expected a stable SemVer in packaging/manifest.json, got '$version'."
}
$tag = "v$version"
if (!$Changelog.Trim() -or $Changelog.StartsWith('@')) {
    throw 'Pass release notes as plain text with -Changelog.'
}
if ($AssetsDirectory -and !$DryRun) {
    throw '-AssetsDirectory is only for dry runs.'
}

$targets = @(
    @{ Platform = 'windows'; Arch = 'x64'; File = 'windows-x86_64' }
    @{ Platform = 'windows'; Arch = 'arm64'; File = 'windows-aarch64' }
    @{ Platform = 'linux'; Arch = 'x64'; File = 'linux-x86_64' }
    @{ Platform = 'linux'; Arch = 'arm64'; File = 'linux-aarch64' }
    @{ Platform = 'macos'; Arch = 'x64'; File = 'macos-x86_64' }
    @{ Platform = 'macos'; Arch = 'arm64'; File = 'macos-aarch64' }
    @{ Platform = 'android'; Arch = 'arm64'; File = 'android' }
    @{ Platform = 'android'; Arch = 'armv7'; File = 'android' }
    @{ Platform = 'android'; Arch = 'x64'; File = 'android' }
)

$commit = git -C $source rev-parse HEAD
if (!$DryRun) {
    if (git -C $source status --porcelain) {
        throw 'Commit all release changes before running this script.'
    }
    gh auth status --hostname github.com
}
if ($DryRun -and !$AssetsDirectory) {
    Write-Output "Dry run: $tag at $commit; build seven ZIPs on GitHub Actions and publish nine targets to $catalogRepo/v2/index.json."
    return
}

$scratch = New-Item -ItemType Directory -Path ([IO.Path]::Combine([IO.Path]::GetTempPath(), "kugou-release-$([guid]::NewGuid())"))
$catalog = Join-Path $scratch.FullName 'catalog'
git clone --quiet --depth 1 --branch main "https://github.com/$catalogRepo.git" $catalog
$indexPath = Join-Path $catalog 'v2/index.json'
$index = Get-Content -LiteralPath $indexPath -Raw | ConvertFrom-Json
$existing = $index.plugins | Where-Object { $_.id -eq 'kugou' -and $_.kind -eq 'provider' }
if (!$DryRun -and ($existing.releases.version -contains $version)) {
    Write-Output "$tag is already in the KMP catalog."
    return
}

if (!$AssetsDirectory) {
    $remoteTag = @(git ls-remote --tags $providerRemote "refs/tags/$tag" "refs/tags/$tag^{}")
    if ($remoteTag.Count -eq 0) {
        git -C $source push $providerRemote "${commit}:refs/tags/$tag"
    } else {
        $tagCommit = ($remoteTag[-1] -split '\s+')[0]
        if ($tagCommit -ne $commit) {
            throw "Remote tag $tag points to $tagCommit, not $commit."
        }
    }

    $deadline = [DateTime]::UtcNow.AddMinutes(10)
    $runId = $null
    do {
        $runId = gh run list --repo $providerRepo --workflow build.yml --branch $tag --event push `
            --commit $commit --limit 1 --json databaseId --jq '.[0].databaseId // empty'
        if (!$runId) { Start-Sleep -Seconds 5 }
    } until ($runId -or [DateTime]::UtcNow -ge $deadline)
    if (!$runId) { throw "GitHub Actions did not report a build for $tag." }
    # 不能对整体结论用 --exit-status：JNI smoke 是 informational 任务，CI 网络
    # 访问不到酷狗上游就会失败，整体 conclusion 跟着变 failure，但 Release 早已
    # 正常产出。真正的判据是 Release 里七个 ZIP + 校验和是否齐备（下面会逐一下载
    # 并比对 SHA-256），所以这里只看结论、不因它中断。
    gh run watch $runId --repo $providerRepo
    $conclusion = gh run view $runId --repo $providerRepo --json conclusion --jq '.conclusion'
    if ($conclusion -ne 'success') {
        Write-Output "Workflow $runId concluded '$conclusion'; release assets must still be complete to continue."
    }

    $AssetsDirectory = Join-Path $scratch.FullName 'assets'
    gh release download $tag --repo $providerRepo --dir $AssetsDirectory --pattern '*.zip' --pattern 'SHA256SUMS.txt'
}
$AssetsDirectory = (Resolve-Path -LiteralPath $AssetsDirectory).Path
$sums = @{}
foreach ($line in Get-Content -LiteralPath (Join-Path $AssetsDirectory 'SHA256SUMS.txt')) {
    if ($line -match '^([0-9a-f]{64}) [ *]([^/\\]+\.zip)$') { $sums[$Matches[2]] = $Matches[1] }
}
foreach ($file in ($targets.File | Sort-Object -Unique)) {
    $zip = "kugou-music-rs-$file.zip"
    $hash = (Get-FileHash -LiteralPath (Join-Path $AssetsDirectory $zip) -Algorithm SHA256).Hash
    if ($hash -ne $sums[$zip]) { throw "SHA-256 mismatch or missing checksum: $zip." }
}

# Older clients read the v1 index and cannot decode the new AccountSession response.
$iconUrl = "https://raw.githubusercontent.com/$providerRepo/master/assets/icon.svg"
$arguments = @($publisher, '--plugin', $source, '--catalog', $catalog, '--version', $version,
    '--changelog', $Changelog, '--release-repo', $providerRepo, '--tag', $tag,
    '--publisher', 'aurora-nasa-1', '--icon', $iconUrl, '--skip-v1', '--include-sha256')
foreach ($target in $targets) {
    $zip = Join-Path $AssetsDirectory "kugou-music-rs-$($target.File).zip"
    $arguments += @('--artifact', "$($target.Platform),$($target.Arch),native,$zip")
}
if (!$DryRun) { $arguments += '--push' }
node @arguments
Write-Output "Catalog checkout: $catalog"
