[CmdletBinding()]
param(
  [ValidateSet("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")]
  [string]$Target = "x86_64-pc-windows-msvc",

  [string[]]$Bundles = @("nsis"),

  [switch]$SkipFrontendBuild,
  [switch]$DryRun
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if ($env:OS -ne "Windows_NT") {
  throw "Windows packaging requires Windows."
}

$ScriptDir = Split-Path -Parent $PSCommandPath
$RootDir = (Resolve-Path (Join-Path $ScriptDir "..")).Path
$UiDir = Join-Path $RootDir "ui"
$TauriCli = Join-Path $UiDir "node_modules\@tauri-apps\cli\tauri.js"
$TauriConfig = Join-Path $RootDir "src-tauri\tauri.conf.json"
$TauriBuildConfig = Join-Path $ScriptDir "tauri.windows.build.config.json"
$VbCableZip = Join-Path $RootDir "VB-CABLE.zip"
$VbCableInstallScript = Join-Path $ScriptDir "install-vb-cable-drivers.ps1"
$VbCableUninstallScript = Join-Path $ScriptDir "uninstall-vb-cable-drivers.ps1"

function Normalize-Bundles {
  param([string[]]$Bundles)

  $AllowedBundles = @("nsis", "msi")
  $NormalizedBundles = @()
  foreach ($Bundle in ($Bundles -split ",")) {
    $Name = $Bundle.Trim().ToLowerInvariant()
    if ($Name.Length -eq 0) {
      continue
    }

    if ($AllowedBundles -notcontains $Name) {
      throw "Unsupported Windows bundle '$Name'. Use nsis, msi, or both."
    }

    $NormalizedBundles += $Name
  }

  if ($NormalizedBundles.Count -eq 0) {
    throw "At least one Windows bundle must be specified."
  }

  return $NormalizedBundles
}

$NormalizedBundles = Normalize-Bundles -Bundles $Bundles
$BundleArg = $NormalizedBundles -join ","

function Format-CommandPart {
  param([string]$Value)

  if ($Value -match '[\s"]') {
    return '"' + ($Value -replace '"', '\"') + '"'
  }

  return $Value
}

function Add-PathEntry {
  param([string]$Directory)

  if ([string]::IsNullOrWhiteSpace($Directory)) {
    return
  }

  if (-not (Test-Path -LiteralPath $Directory)) {
    return
  }

  $CurrentPath = [string]$env:Path
  $PathEntries = $CurrentPath -split ";" | Where-Object { $_.Length -gt 0 }
  if ($PathEntries -notcontains $Directory) {
    $env:Path = $Directory + ";" + $CurrentPath
  }
}

function Resolve-CargoPath {
  $CargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
  if ($null -ne $CargoCommand) {
    return $CargoCommand.Source
  }

  $Candidates = @()
  if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) {
    $Candidates += Join-Path $env:CARGO_HOME "bin\cargo.exe"
  }

  if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
    $Candidates += Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
  }

  foreach ($Candidate in $Candidates) {
    if (Test-Path -LiteralPath $Candidate) {
      return (Resolve-Path -LiteralPath $Candidate).Path
    }
  }

  return ""
}

function Ensure-Cargo {
  $CargoPath = Resolve-CargoPath
  if ([string]::IsNullOrWhiteSpace($CargoPath)) {
    throw "Cargo was not found. Install Rust with rustup, or add %USERPROFILE%\.cargo\bin to PATH before running this script."
  }

  Add-PathEntry -Directory (Split-Path -Parent $CargoPath)
}

function Read-TauriAppVersion {
  param(
    [Parameter(Mandatory = $true)]
    [string]$ConfigPath
  )

  if (-not (Test-Path -LiteralPath $ConfigPath -PathType Leaf)) {
    throw "Missing Tauri config: $ConfigPath"
  }

  $Config = Get-Content -LiteralPath $ConfigPath -Raw | ConvertFrom-Json
  $Version = [string]$Config.version
  if ([string]::IsNullOrWhiteSpace($Version)) {
    throw "Missing version in Tauri config: $ConfigPath"
  }

  return $Version
}

function Ensure-VbCableDriverPackage {
  param(
    [Parameter(Mandatory = $true)]
    [string]$PackagePath,

    [Parameter(Mandatory = $true)]
    [string]$InstallScriptPath,

    [Parameter(Mandatory = $true)]
    [string]$UninstallScriptPath
  )

  if (-not (Test-Path -LiteralPath $PackagePath -PathType Leaf)) {
    throw "Missing VB-CABLE driver package: $PackagePath"
  }

  if (-not (Test-Path -LiteralPath $InstallScriptPath -PathType Leaf)) {
    throw "Missing VB-CABLE driver install helper: $InstallScriptPath"
  }

  if (-not (Test-Path -LiteralPath $UninstallScriptPath -PathType Leaf)) {
    throw "Missing VB-CABLE driver uninstall helper: $UninstallScriptPath"
  }

  $RequiredEntries = @(
    "VB-CABLE/VBCABLE_A_Driver_Pack43/vbMmeCablea64_win7.inf",
    "VB-CABLE/VBCABLE_A_Driver_Pack43/vbaudio_cablea64_win7.cat",
    "VB-CABLE/VBCABLE_A_Driver_Pack43/vbaudio_cablea64_win7.sys",
    "VB-CABLE/VBCABLE_B_Driver_Pack43/vbMmeCableb64_win7.inf",
    "VB-CABLE/VBCABLE_B_Driver_Pack43/vbaudio_cableb64_win7.cat",
    "VB-CABLE/VBCABLE_B_Driver_Pack43/vbaudio_cableb64_win7.sys"
  )

  $Entries = & tar -tf $PackagePath
  $ExitCode = $LASTEXITCODE
  if ($ExitCode -ne 0) {
    throw "Unable to inspect VB-CABLE.zip with tar; exit code $ExitCode"
  }

  foreach ($Entry in $RequiredEntries) {
    if ($Entries -notcontains $Entry) {
      throw "VB-CABLE.zip is missing required driver file: $Entry"
    }
  }

  $env:XINGYI_VBCABLE_ZIP = (Resolve-Path -LiteralPath $PackagePath).Path
  $env:XINGYI_VBCABLE_INSTALL_SCRIPT = (Resolve-Path -LiteralPath $InstallScriptPath).Path
  $env:XINGYI_VBCABLE_UNINSTALL_SCRIPT = (Resolve-Path -LiteralPath $UninstallScriptPath).Path
  Write-Host "VB-CABLE A/B drivers will be embedded and installed silently before the app files."
}

function Invoke-CheckedCommand {
  param(
    [Parameter(Mandatory = $true)]
    [string]$FilePath,

    [Parameter(Mandatory = $true)]
    [string[]]$Arguments,

    [string]$WorkingDirectory = ""
  )

  $CommandLine = @($FilePath) + $Arguments | ForEach-Object { Format-CommandPart $_ }
  $CommandPrefix = ""
  if ($WorkingDirectory.Length -gt 0) {
    $CommandPrefix = "[cwd $(Format-CommandPart $WorkingDirectory)] "
  }

  Write-Host ("> " + $CommandPrefix + ($CommandLine -join " "))

  if ($DryRun) {
    return
  }

  $PreviousLocation = ""
  if ($WorkingDirectory.Length -gt 0) {
    $PreviousLocation = (Get-Location).ProviderPath
  }

  try {
    if ($WorkingDirectory.Length -gt 0) {
      Set-Location -LiteralPath $WorkingDirectory
    }

    & $FilePath @Arguments
    $ExitCode = $LASTEXITCODE
  }
  finally {
    if ($PreviousLocation.Length -gt 0) {
      Set-Location -LiteralPath $PreviousLocation
    }
  }

  if ($ExitCode -ne 0) {
    throw "$FilePath failed with exit code $ExitCode"
  }
}

function Resolve-NsisArchName {
  param([string]$Target)

  if ($Target -eq "x86_64-pc-windows-msvc") {
    return "x64"
  }

  if ($Target -eq "aarch64-pc-windows-msvc") {
    return "arm64"
  }

  throw "Unsupported NSIS target architecture: $Target"
}

function Resolve-MakensisPath {
  $MakensisCommand = Get-Command makensis -ErrorAction SilentlyContinue
  if ($null -ne $MakensisCommand) {
    return $MakensisCommand.Source
  }

  if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    $Candidate = Join-Path $env:LOCALAPPDATA "tauri\NSIS\makensis.exe"
    if (Test-Path -LiteralPath $Candidate -PathType Leaf) {
      return (Resolve-Path -LiteralPath $Candidate).Path
    }
  }

  throw "makensis.exe was not found. Run the Tauri NSIS build once so the NSIS toolchain is installed."
}

function Resolve-BundleDir {
  param([string]$Target)

  $TargetBundleDir = Join-Path $RootDir "target\$Target\release\bundle"
  if (Test-Path -LiteralPath $TargetBundleDir) {
    return $TargetBundleDir
  }

  $DefaultBundleDir = Join-Path $RootDir "target\release\bundle"
  if (Test-Path -LiteralPath $DefaultBundleDir) {
    return $DefaultBundleDir
  }

  return ""
}

function Resolve-WindowsBundleArtifacts {
  param(
    [Parameter(Mandatory = $true)]
    [string]$BundleDir,

    [Parameter(Mandatory = $true)]
    [string[]]$Bundles,

    [Parameter(Mandatory = $true)]
    [string]$Target,

    [Parameter(Mandatory = $true)]
    [string]$AppVersion
  )

  $Artifacts = @()
  $ArtifactArch = Resolve-NsisArchName -Target $Target

  if ($Bundles -contains "nsis") {
    $NsisDir = Join-Path $BundleDir "nsis"
    if (Test-Path -LiteralPath $NsisDir) {
      $Artifacts += @(
        Get-ChildItem -LiteralPath $NsisDir -Filter "*_${AppVersion}_${ArtifactArch}-setup.exe" -File
      )
    }
  }

  if ($Bundles -contains "msi") {
    $MsiDir = Join-Path $BundleDir "msi"
    if (Test-Path -LiteralPath $MsiDir) {
      $Artifacts += @(
        Get-ChildItem -LiteralPath $MsiDir -Filter "*_${AppVersion}_${ArtifactArch}*.msi" -File
      )
    }
  }

  return @($Artifacts | Sort-Object FullName)
}

function Patch-NsisMaintenanceUninstallFlow {
  param(
    [Parameter(Mandatory = $true)]
    [string]$InstallerScriptPath
  )

  $Text = [System.IO.File]::ReadAllText($InstallerScriptPath)
  if ($Text.Contains("User selected uninstall-only for the same installed version")) {
    return $false
  }

  $Patch = @'
    ${EndIf}

    ; User selected uninstall-only for the same installed version. Exit after
    ; the nested uninstaller completes instead of returning to the install flow.
    ${If} $UpdateMode <> 1
    ${AndIf} $WixMode <> 1
    ${AndIf} $R0 = 0
    ${AndIf} $ReinstallPageCheck = 2
      Quit
    ${EndIf}
  reinst_done:
FunctionEnd
'@

  $Pattern = '(?m)^    \$\{EndIf\}\r?\n  reinst_done:\r?\nFunctionEnd'
  $Match = [regex]::Match($Text, $Pattern)
  if (-not $Match.Success) {
    throw "Unable to patch NSIS maintenance uninstall flow; expected PageLeaveReinstall marker was not found."
  }

  $PatchedText = $Text.Remove($Match.Index, $Match.Length).Insert($Match.Index, $Patch)
  [System.IO.File]::WriteAllText($InstallerScriptPath, $PatchedText)
  return $true
}

function Invoke-PatchedNsisRebuild {
  param(
    [Parameter(Mandatory = $true)]
    [string]$Target,

    [Parameter(Mandatory = $true)]
    [string]$BundleDir,

    [Parameter(Mandatory = $true)]
    [string]$AppVersion
  )

  $NsisArch = Resolve-NsisArchName -Target $Target
  $NsisDir = Join-Path $RootDir "target\$Target\release\nsis\$NsisArch"
  $InstallerScript = Join-Path $NsisDir "installer.nsi"

  if (-not (Test-Path -LiteralPath $InstallerScript -PathType Leaf)) {
    throw "Generated NSIS script was not found: $InstallerScript"
  }

  $NsisArtifactFilter = "*_${AppVersion}_${NsisArch}-setup.exe"
  $NsisArtifacts = @(
    Get-ChildItem -LiteralPath (Join-Path $BundleDir "nsis") -Filter $NsisArtifactFilter -File |
      Sort-Object FullName
  )

  if ($NsisArtifacts.Count -ne 1) {
    $FoundArtifacts = @(
      Get-ChildItem -LiteralPath (Join-Path $BundleDir "nsis") -Filter "*.exe" -File |
        Select-Object -ExpandProperty Name |
        Sort-Object
    )
    throw "Expected exactly one current-version NSIS artifact matching $NsisArtifactFilter, found $($NsisArtifacts.Count). Available NSIS artifacts: $($FoundArtifacts -join ', ')"
  }

  $Patched = Patch-NsisMaintenanceUninstallFlow -InstallerScriptPath $InstallerScript
  if (-not $Patched) {
    Write-Host "Generated NSIS script already has the maintenance uninstall patch."
  }

  $Makensis = Resolve-MakensisPath
  Invoke-CheckedCommand -FilePath $Makensis -WorkingDirectory $NsisDir -Arguments @("/INPUTCHARSET", "UTF8", "installer.nsi")

  $NsisOutput = Join-Path $NsisDir "nsis-output.exe"
  if (-not (Test-Path -LiteralPath $NsisOutput -PathType Leaf)) {
    throw "Patched makensis run did not create expected output: $NsisOutput"
  }

  Move-Item -LiteralPath $NsisOutput -Destination $NsisArtifacts[0].FullName -Force
  Write-Host "Rebuilt NSIS installer with maintenance uninstall exit patch."
}

Ensure-VbCableDriverPackage -PackagePath $VbCableZip -InstallScriptPath $VbCableInstallScript -UninstallScriptPath $VbCableUninstallScript
$AppVersion = Read-TauriAppVersion -ConfigPath $TauriConfig

if (-not $SkipFrontendBuild) {
  Invoke-CheckedCommand -FilePath "corepack" -Arguments @("pnpm", "--dir", $UiDir, "build")
}

Ensure-Cargo

Invoke-CheckedCommand -FilePath "node" -WorkingDirectory $RootDir -Arguments @(
  $TauriCli,
  "build",
  "--target",
  $Target,
  "--bundles",
  $BundleArg,
  "--config",
  $TauriBuildConfig,
  "--ci"
)

if ($DryRun) {
  Write-Host "Dry run complete."
  exit 0
}

$BundleDir = Resolve-BundleDir -Target $Target

if ([string]::IsNullOrWhiteSpace($BundleDir)) {
  Write-Warning "Build finished, but no bundle directory was found."
  exit 0
}

if ($NormalizedBundles -contains "nsis") {
  Invoke-PatchedNsisRebuild -Target $Target -BundleDir $BundleDir -AppVersion $AppVersion
}

$Artifacts = @(
  Resolve-WindowsBundleArtifacts -BundleDir $BundleDir -Bundles $NormalizedBundles -Target $Target -AppVersion $AppVersion
)

if ($Artifacts.Count -eq 0) {
  Write-Warning "Build finished, but no Windows installer artifacts were found in $BundleDir."
  exit 0
}

Write-Host "Created Windows artifacts:"
foreach ($Artifact in $Artifacts) {
  Write-Host ("  " + $Artifact.FullName)
}
