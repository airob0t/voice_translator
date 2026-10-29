param()

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$script:TargetHardwareIds = @("VBAudioVACAWDM", "VBAudioVACBWDM")
$script:TargetOriginalInfNames = @("vbMmeCablea64_win7.inf", "vbMmeCableb64_win7.inf")
$script:TargetAudioDeviceNameFragmentGroups = @(
  @("VB-CABLE A", "VB-Audio Cable A"),
  @("VB-CABLE B", "VB-Audio Cable B")
)
$script:AnyDriverRemoved = $false
$script:RebootRequired = $false

function Test-StringEqualsAny {
  param(
    [Parameter(Mandatory = $true)]
    [AllowEmptyString()]
    [string]$Value,

    [Parameter(Mandatory = $true)]
    [string[]]$ExpectedValues
  )

  foreach ($ExpectedValue in $ExpectedValues) {
    if ([string]::Equals($Value, $ExpectedValue, [System.StringComparison]::OrdinalIgnoreCase)) {
      return $true
    }
  }

  return $false
}

function Test-StringContainsAny {
  param(
    [Parameter(Mandatory = $true)]
    [AllowEmptyString()]
    [string]$Value,

    [Parameter(Mandatory = $true)]
    [string[]]$ExpectedFragments
  )

  foreach ($ExpectedFragment in $ExpectedFragments) {
    if ($Value.IndexOf($ExpectedFragment, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
      return $true
    }
  }

  return $false
}

function Test-VbCableAudioDeviceName {
  param(
    [Parameter(Mandatory = $true)]
    [AllowEmptyString()]
    [string]$Name
  )

  foreach ($ExpectedFragments in $script:TargetAudioDeviceNameFragmentGroups) {
    if (Test-StringContainsAny -Value $Name -ExpectedFragments $ExpectedFragments) {
      return $true
    }
  }

  return $false
}

function Get-TargetVbCableDevices {
  $Devices = @(
    Get-CimInstance -ClassName Win32_PnPEntity -ErrorAction Stop |
      Where-Object {
        $HardwareIds = @($_.HardwareID)
        $HasTargetHardwareId = $false
        foreach ($HardwareId in $HardwareIds) {
          if (Test-StringEqualsAny -Value ([string]$HardwareId) -ExpectedValues $script:TargetHardwareIds) {
            $HasTargetHardwareId = $true
            break
          }
        }

        $IsRootMediaDevice = ([string]$_.DeviceID).StartsWith("ROOT\MEDIA\", [System.StringComparison]::OrdinalIgnoreCase)
        $HasTargetName = Test-VbCableAudioDeviceName -Name ([string]$_.Name)

        $HasTargetHardwareId -or ($IsRootMediaDevice -and $HasTargetName)
      } |
      Select-Object -Property Name, DeviceID, HardwareID
  )

  return $Devices
}

function Get-TargetVbCableDriverPackages {
  param(
    [object[]]$TargetDevices
  )

  $DriverPackages = New-Object System.Collections.Generic.List[string]
  $TargetDeviceIds = @($TargetDevices | ForEach-Object { $_.DeviceID })

  if ($TargetDeviceIds.Count -gt 0) {
    $SignedDrivers = @(
      Get-CimInstance -ClassName Win32_PnPSignedDriver -ErrorAction Stop |
        Where-Object {
          $TargetDeviceIds -contains $_.DeviceID -and
            -not [string]::IsNullOrWhiteSpace($_.InfName) -and
            ([string]$_.InfName) -match '^oem\d+\.inf$'
        }
    )

    foreach ($SignedDriver in $SignedDrivers) {
      $DriverPackages.Add([string]$SignedDriver.InfName)
    }
  }

  $DriverRows = @(& pnputil.exe /enum-drivers /class Media /format csv | ConvertFrom-Csv)
  foreach ($DriverRow in $DriverRows) {
    if (
      [string]::Equals([string]$DriverRow.ProviderName, "VB-Audio Software", [System.StringComparison]::OrdinalIgnoreCase) -and
      (Test-StringEqualsAny -Value ([string]$DriverRow.OriginalName) -ExpectedValues $script:TargetOriginalInfNames) -and
      ([string]$DriverRow.DriverName) -match '^oem\d+\.inf$'
    ) {
      $DriverPackages.Add([string]$DriverRow.DriverName)
    }
  }

  return @($DriverPackages | Sort-Object -Unique)
}

function Invoke-PnPUtil {
  param(
    [Parameter(Mandatory = $true)]
    [string[]]$Arguments
  )

  & pnputil.exe @Arguments
  $ExitCode = $LASTEXITCODE

  if ($ExitCode -eq 3010) {
    $script:RebootRequired = $true
    return
  }

  if ($ExitCode -ne 0) {
    throw "pnputil.exe $($Arguments -join ' ') failed with exit code $ExitCode"
  }
}

try {
  $TargetDevices = @(Get-TargetVbCableDevices)
  $DriverPackages = @(Get-TargetVbCableDriverPackages -TargetDevices $TargetDevices)

  if ($TargetDevices.Count -eq 0 -and $DriverPackages.Count -eq 0) {
    Write-Host "Driver is not installed; no changes were made."
    exit 0
  }

  foreach ($TargetDevice in $TargetDevices) {
    Write-Host "Removing driver device $($TargetDevice.DeviceID)"
    Invoke-PnPUtil -Arguments @("/remove-device", [string]$TargetDevice.DeviceID, "/force")
    $script:AnyDriverRemoved = $true
  }

  foreach ($DriverPackage in $DriverPackages) {
    Write-Host "Deleting driver package $DriverPackage"
    Invoke-PnPUtil -Arguments @("/delete-driver", $DriverPackage, "/uninstall", "/force")
    $script:AnyDriverRemoved = $true
  }

  if ($script:AnyDriverRemoved -or $script:RebootRequired) {
    Write-Host "Driver was removed; restart Windows manually for the change to take effect."
    exit 3010
  }

  Write-Host "Driver is not installed; no changes were made."
  exit 0
} catch {
  Write-Error $_
  exit 1
}
