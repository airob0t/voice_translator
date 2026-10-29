[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$ArchivePath = Join-Path $PSScriptRoot "VB-CABLE.zip"
$ExtractRoot = Join-Path $PSScriptRoot "VB-CABLE-extracted"
$DriverRoot = Join-Path $ExtractRoot "VB-CABLE"
$script:AnyDriverInstalled = $false
$script:RebootRequired = $false
$script:RequiredDriverHardwareIds = @("VBAudioVACAWDM", "VBAudioVACBWDM")

function Assert-FileExists {
  param(
    [Parameter(Mandatory = $true)]
    [string]$Path
  )

  if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
    throw "Missing required file: $Path"
  }
}

function Invoke-NativeCommand {
  param(
    [Parameter(Mandatory = $true)]
    [string]$FilePath,

    [Parameter(Mandatory = $true)]
    [string[]]$Arguments
  )

  & $FilePath @Arguments
  $ExitCode = $LASTEXITCODE
  if ($ExitCode -ne 0) {
    throw "$FilePath failed with exit code $ExitCode"
  }
}

function Get-InfStringValue {
  param(
    [Parameter(Mandatory = $true)]
    [string]$InfPath,

    [Parameter(Mandatory = $true)]
    [string]$Name
  )

  $Pattern = "^\s*$([regex]::Escape($Name))\s*=\s*`"(?<value>[^`"]+)`"\s*$"
  foreach ($Line in Get-Content -LiteralPath $InfPath) {
    $Match = [regex]::Match($Line, $Pattern)
    if ($Match.Success) {
      return $Match.Groups["value"].Value
    }
  }

  throw "Missing INF string '$Name' in $InfPath"
}

function Get-InstalledDriverHardwareIds {
  return @(
    Get-CimInstance -ClassName Win32_PnPEntity -ErrorAction Stop |
      ForEach-Object { $_.HardwareID } |
      Where-Object { -not [string]::IsNullOrWhiteSpace($_) } |
      ForEach-Object { [string]$_ }
  )
}

function Test-StringEqualsAny {
  param(
    [AllowNull()]
    [string]$Value,

    [string[]]$ExpectedValues
  )

  foreach ($ExpectedValue in $ExpectedValues) {
    if ([string]::Equals($Value, $ExpectedValue, [System.StringComparison]::OrdinalIgnoreCase)) {
      return $true
    }
  }

  return $false
}

function Test-DriverHardwareIdInstalled {
  param(
    [Parameter(Mandatory = $true)]
    [string]$HardwareId
  )

  foreach ($InstalledHardwareId in Get-InstalledDriverHardwareIds) {
    if ([string]::Equals($InstalledHardwareId, $HardwareId, [System.StringComparison]::OrdinalIgnoreCase)) {
      return $true
    }
  }

  return $false
}

function Test-VbCableDriversInstalled {
  $InstalledHardwareIds = @(Get-InstalledDriverHardwareIds)

  foreach ($RequiredHardwareId in $script:RequiredDriverHardwareIds) {
    if (-not (Test-StringEqualsAny -Value $RequiredHardwareId -ExpectedValues $InstalledHardwareIds)) {
      return $false
    }
  }

  return $true
}

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class XingyiVbCableSetupApi
{
    private const uint DICD_GENERATE_ID = 0x00000001;
    private const uint SPDRP_HARDWAREID = 0x00000001;
    private const uint DIF_REGISTERDEVICE = 0x00000019;
    private const uint INSTALLFLAG_FORCE = 0x00000001;
    private const uint INSTALLFLAG_NONINTERACTIVE = 0x00000004;
    private static readonly IntPtr INVALID_HANDLE_VALUE = new IntPtr(-1);

    [StructLayout(LayoutKind.Sequential)]
    private struct SP_DEVINFO_DATA
    {
        public uint cbSize;
        public Guid ClassGuid;
        public uint DevInst;
        public IntPtr Reserved;
    }

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern IntPtr SetupDiCreateDeviceInfoList(
        ref Guid ClassGuid,
        IntPtr hwndParent);

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool SetupDiCreateDeviceInfo(
        IntPtr DeviceInfoSet,
        string DeviceName,
        ref Guid ClassGuid,
        string DeviceDescription,
        IntPtr hwndParent,
        uint CreationFlags,
        ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool SetupDiGetINFClass(
        string InfName,
        out Guid ClassGuid,
        StringBuilder ClassName,
        uint ClassNameSize,
        out uint RequiredSize);

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool SetupDiSetDeviceRegistryProperty(
        IntPtr DeviceInfoSet,
        ref SP_DEVINFO_DATA DeviceInfoData,
        uint Property,
        byte[] PropertyBuffer,
        uint PropertyBufferSize);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiCallClassInstaller(
        uint InstallFunction,
        IntPtr DeviceInfoSet,
        ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiDestroyDeviceInfoList(IntPtr DeviceInfoSet);

    [DllImport("newdev.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool UpdateDriverForPlugAndPlayDevices(
        IntPtr hwndParent,
        string HardwareId,
        string FullInfPath,
        uint InstallFlags,
        out bool RebootRequired);

    public static bool InstallRootEnumeratedDriver(string hardwareId, string infPath, string displayName)
    {
        uint requiredSize;
        Guid classGuid;
        StringBuilder className = new StringBuilder(256);
        if (!SetupDiGetINFClass(infPath, out classGuid, className, (uint)className.Capacity, out requiredSize))
        {
            ThrowLastWin32Error("SetupDiGetINFClass");
        }

        IntPtr deviceInfoSet = SetupDiCreateDeviceInfoList(ref classGuid, IntPtr.Zero);
        if (deviceInfoSet == INVALID_HANDLE_VALUE || deviceInfoSet == IntPtr.Zero)
        {
            ThrowLastWin32Error("SetupDiCreateDeviceInfoList");
        }

        try
        {
            SP_DEVINFO_DATA deviceInfoData = new SP_DEVINFO_DATA();
            deviceInfoData.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA));

            if (!SetupDiCreateDeviceInfo(
                    deviceInfoSet,
                    className.ToString(),
                    ref classGuid,
                    displayName,
                    IntPtr.Zero,
                    DICD_GENERATE_ID,
                    ref deviceInfoData))
            {
                ThrowLastWin32Error("SetupDiCreateDeviceInfo");
            }

            byte[] hardwareIdBytes = Encoding.Unicode.GetBytes(hardwareId + "\0\0");
            if (!SetupDiSetDeviceRegistryProperty(
                    deviceInfoSet,
                    ref deviceInfoData,
                    SPDRP_HARDWAREID,
                    hardwareIdBytes,
                    (uint)hardwareIdBytes.Length))
            {
                ThrowLastWin32Error("SetupDiSetDeviceRegistryProperty");
            }

            if (!SetupDiCallClassInstaller(DIF_REGISTERDEVICE, deviceInfoSet, ref deviceInfoData))
            {
                ThrowLastWin32Error("SetupDiCallClassInstaller DIF_REGISTERDEVICE");
            }
        }
        finally
        {
            SetupDiDestroyDeviceInfoList(deviceInfoSet);
        }

        bool rebootRequired;
        uint installFlags = INSTALLFLAG_FORCE | INSTALLFLAG_NONINTERACTIVE;
        if (!UpdateDriverForPlugAndPlayDevices(
                IntPtr.Zero,
                hardwareId,
                infPath,
                installFlags,
                out rebootRequired))
        {
            ThrowLastWin32Error("UpdateDriverForPlugAndPlayDevices");
        }

        return rebootRequired;
    }

    private static void ThrowLastWin32Error(string operation)
    {
        int error = Marshal.GetLastWin32Error();
        throw new Win32Exception(error, operation + " failed with Win32 error " + error);
    }
}
'@

function Install-VbCableDriver {
  param(
    [Parameter(Mandatory = $true)]
    [string]$PackageDirectory,

    [Parameter(Mandatory = $true)]
    [string]$InfName,

    [Parameter(Mandatory = $true)]
    [string]$HardwareId
  )

  if (Test-DriverHardwareIdInstalled -HardwareId $HardwareId) {
    Write-Host "Driver component is already installed; skipping."
    return
  }

  $InfPath = Join-Path $PackageDirectory $InfName
  Assert-FileExists -Path $InfPath
  $DisplayName = Get-InfStringValue -InfPath $InfPath -Name "DeviceName"

  Write-Host "Installing driver silently..."
  $DriverRequestedReboot = [XingyiVbCableSetupApi]::InstallRootEnumeratedDriver(
    $HardwareId,
    $InfPath,
    $DisplayName
  )

  $script:AnyDriverInstalled = $true
  if ($DriverRequestedReboot) {
    $script:RebootRequired = $true
  }
}

try {
  if (Test-VbCableDriversInstalled) {
    Write-Host "Driver is already installed; SkipInstall."
    Write-Host "Driver is already installed; no changes were made."
    exit 0
  }

  Assert-FileExists -Path $ArchivePath

  if (Test-Path -LiteralPath $ExtractRoot) {
    Remove-Item -LiteralPath $ExtractRoot -Recurse -Force
  }
  New-Item -ItemType Directory -Path $ExtractRoot | Out-Null

  Invoke-NativeCommand -FilePath "tar.exe" -Arguments @("-xf", $ArchivePath, "-C", $ExtractRoot)

  $CableAPackage = Join-Path $DriverRoot "VBCABLE_A_Driver_Pack43"
  $CableBPackage = Join-Path $DriverRoot "VBCABLE_B_Driver_Pack43"

  Assert-FileExists -Path (Join-Path $CableAPackage "vbMmeCablea64_win7.inf")
  Assert-FileExists -Path (Join-Path $CableBPackage "vbMmeCableb64_win7.inf")

  Install-VbCableDriver `
    -PackageDirectory $CableAPackage `
    -InfName "vbMmeCablea64_win7.inf" `
    -HardwareId "VBAudioVACAWDM"

  Install-VbCableDriver `
    -PackageDirectory $CableBPackage `
    -InfName "vbMmeCableb64_win7.inf" `
    -HardwareId "VBAudioVACBWDM"

  if (-not (Test-VbCableDriversInstalled)) {
    throw "Driver installation completed but required hardware IDs were not found."
  }

  if ($script:AnyDriverInstalled -or $script:RebootRequired) {
    Write-Host "Driver installation completed; restart requested."
    exit 3010
  }

  Write-Host "Driver is already installed; no changes were made."
  exit 0
}
catch {
  Write-Error $_
  exit 1
}
