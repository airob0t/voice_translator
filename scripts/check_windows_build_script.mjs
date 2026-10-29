import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { resolve } from "node:path";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const scriptPath = resolve(root, "scripts/build_windows.ps1");
const tauriBuildConfigPath = resolve(
  root,
  "scripts/tauri.windows.build.config.json",
);
const vbCableHookPath = resolve(root, "scripts/vb-cable-driver-install.nsh");
const vbCableInstallScriptPath = resolve(
  root,
  "scripts/install-vb-cable-drivers.ps1",
);
const vbCableUninstallScriptPath = resolve(
  root,
  "scripts/uninstall-vb-cable-drivers.ps1",
);
const nsisSimpChineseLanguagePath = resolve(
  root,
  "scripts/nsis-languages/SimpChinese.nsh",
);
const generatedNsisPath = resolve(
  root,
  "target/x86_64-pc-windows-msvc/release/nsis/x64/installer.nsi",
);
const packageJsonPath = resolve(root, "ui/package.json");

const failures = [];

function expectContract(name, condition, detail) {
  if (!condition) failures.push(`${name}: ${detail}`);
}

const packageJson = JSON.parse(readFileSync(packageJsonPath, "utf8"));
const script = existsSync(scriptPath) ? readFileSync(scriptPath, "utf8") : "";
const vbCableHook = existsSync(vbCableHookPath)
  ? readFileSync(vbCableHookPath, "utf8")
  : "";
const vbCableHookUserVisibleText = [
  ...vbCableHook.matchAll(
    /!define\s+MUI_FINISHPAGE_TEXT_REBOOT(?:NOW|LATER)?\s+"([^"]*)"/g,
  ),
  ...vbCableHook.matchAll(/\bDetailPrint\s+"([^"]*)"/g),
  ...vbCableHook.matchAll(/\bMessageBox\s+[^\r\n"]+\s+"([^"]*)"/g),
]
  .map((match) => match[1])
  .join("\n");
const vbCablePreUninstallHook =
  vbCableHook.match(/!macro\s+NSIS_HOOK_PREUNINSTALL[\s\S]*?!macroend/)?.[0] ??
  "";
const vbCablePostUninstallHook =
  vbCableHook.match(/!macro\s+NSIS_HOOK_POSTUNINSTALL[\s\S]*?!macroend/)?.[0] ??
  "";
const vbCableInstallScript = existsSync(vbCableInstallScriptPath)
  ? readFileSync(vbCableInstallScriptPath, "utf8")
  : "";
const vbCableUninstallScript = existsSync(vbCableUninstallScriptPath)
  ? readFileSync(vbCableUninstallScriptPath, "utf8")
  : "";
const nsisSimpChineseLanguage = existsSync(nsisSimpChineseLanguagePath)
  ? readFileSync(nsisSimpChineseLanguagePath, "utf8")
  : "";
const generatedNsis = existsSync(generatedNsisPath)
  ? readFileSync(generatedNsisPath, "utf8")
  : "";
const tauriBuildConfig = existsSync(tauriBuildConfigPath)
  ? JSON.parse(readFileSync(tauriBuildConfigPath, "utf8"))
  : null;
const nsisConfig = tauriBuildConfig?.bundle?.windows?.nsis;

expectContract(
  "PowerShell build script exists",
  existsSync(scriptPath),
  "expected scripts/build_windows.ps1",
);

expectContract(
  "package script entry exists",
  packageJson.scripts?.["build:windows"] ===
    "powershell -NoProfile -ExecutionPolicy Bypass -File ../scripts/build_windows.ps1",
  "expected ui/package.json to expose pnpm build:windows",
);

expectContract(
  "Windows host guard",
  /\$env:OS\s+-ne\s+["']Windows_NT["']/.test(script),
  "expected the script to stop on non-Windows hosts",
);

expectContract(
  "frontend build step",
  /corepack[\s\S]*pnpm[\s\S]*--dir[\s\S]*\$UiDir[\s\S]*build/.test(script),
  "expected the script to build ui/dist before packaging",
);

expectContract(
  "Tauri Windows packaging step",
  /node_modules\\@tauri-apps\\cli\\tauri\.js/.test(script) &&
    /build[\s\S]*--target[\s\S]*\$Target/.test(script) &&
    /--target[\s\S]*\$Target/.test(script) &&
    /--bundles[\s\S]*\$BundleArg/.test(script),
  "expected the script to run the local Tauri CLI with target and bundle arguments",
);

expectContract(
  "Tauri build runs from repository root",
  /WorkingDirectory[\s\S]*\$RootDir/.test(script),
  "expected Tauri build to run with the repository root as working directory",
);

expectContract(
  "bundle argument normalization",
  /Normalize-Bundles/.test(script) && /\$Bundles\s+-split\s+","/.test(script),
  "expected -Bundles to accept comma-separated values",
);

expectContract(
  "duplicate frontend build disabled",
  existsSync(tauriBuildConfigPath) &&
    tauriBuildConfig?.build?.beforeBuildCommand === null &&
    /tauri\.windows\.build\.config\.json/.test(script),
  "expected the script to pass a Tauri config file that disables beforeBuildCommand",
);

expectContract(
  "Rust cargo preflight",
  /function\s+Ensure-Cargo/.test(script) &&
    /Get-Command\s+cargo/.test(script) &&
    /\.cargo\\bin\\cargo\.exe/.test(script) &&
    /Ensure-Cargo\s*\n/.test(script),
  "expected the script to ensure cargo is on PATH before invoking Tauri",
);

expectContract(
  "artifact enumeration handles a single installer",
  /\$Artifacts\s*=\s*@\(/.test(script),
  "expected artifact enumeration to force array semantics before checking Count",
);

expectContract(
  "patched NSIS rebuild selects current version artifact",
  /Read-TauriAppVersion/.test(script) &&
    /\*_\$\{AppVersion\}_\$\{NsisArch\}-setup\.exe/.test(script) &&
    !/Expected exactly one NSIS artifact to rewrite, found/.test(script),
  "expected the patched NSIS rebuild to select the current version and architecture installer instead of failing when stale installers remain",
);

expectContract(
  "final artifact summary excludes stale versions",
  /Resolve-WindowsBundleArtifacts/.test(script) &&
    /-AppVersion\s+\$AppVersion/.test(script) &&
    /\*_\$\{AppVersion\}_\$\{NsisArch\}-setup\.exe/.test(script),
  "expected the final artifact summary to list only artifacts for the current version and target architecture",
);

expectContract(
  "maintenance uninstall exits instead of continuing install",
  /Patch-NsisMaintenanceUninstallFlow/.test(script) &&
    /Invoke-PatchedNsisRebuild/.test(script) &&
    /makensis/.test(script) &&
    /reinst_done:/.test(script) &&
    /\$ReinstallPageCheck\s*=\s*2/.test(script) &&
    /\$R0\s*=\s*0/.test(script) &&
    /Quit/.test(script),
  "expected the build script to patch Tauri's same-version uninstall-only path so it exits instead of proceeding to install pages",
);

expectContract(
  "patched NSIS rebuild reads UTF-8 scripts",
  /Invoke-CheckedCommand\s+-FilePath\s+\$Makensis[\s\S]*-Arguments\s+@\([^)]*\/INPUTCHARSET[^)]*UTF8[^)]*installer\.nsi[^)]*\)/.test(
    script,
  ),
  "expected the patched makensis rebuild to read installer.nsi as UTF-8 so Chinese product text is not decoded as the system ANSI code page",
);

expectContract(
  "VB-CABLE package preflight",
  /VB-CABLE\.zip/.test(script) &&
    /Ensure-VbCableDriverPackage/.test(script) &&
    /\$env:XINGYI_VBCABLE_ZIP/.test(script) &&
    /\$env:XINGYI_VBCABLE_INSTALL_SCRIPT/.test(script) &&
    /\$env:XINGYI_VBCABLE_UNINSTALL_SCRIPT/.test(script) &&
    /VBCABLE_A_Driver_Pack43/.test(script) &&
    /VBCABLE_B_Driver_Pack43/.test(script),
  "expected the build script to verify VB-CABLE.zip and expose install/uninstall helpers to NSIS",
);

expectContract(
  "NSIS runs elevated for driver install",
  nsisConfig?.installMode === "perMachine",
  "expected Windows NSIS installMode to be perMachine so SetupAPI can install drivers",
);

expectContract(
  "NSIS driver hook configured",
  nsisConfig?.installerHooks === "../scripts/vb-cable-driver-install.nsh",
  "expected Tauri NSIS installerHooks to include scripts/vb-cable-driver-install.nsh",
);

expectContract(
  "NSIS installer and uninstaller use Simplified Chinese",
  Array.isArray(nsisConfig?.languages) &&
    nsisConfig.languages.length === 1 &&
    nsisConfig.languages[0] === "SimpChinese" &&
    nsisConfig?.customLanguageFiles?.SimpChinese ===
      "../scripts/nsis-languages/SimpChinese.nsh" &&
    existsSync(nsisSimpChineseLanguagePath) &&
    /LangString\s+uninstallApp\s+\$\{LANG_SIMPCHINESE\}\s+"卸载 \$\{PRODUCTNAME\}"/.test(
      nsisSimpChineseLanguage,
    ) &&
    /LangString\s+unableToUninstall\s+\$\{LANG_SIMPCHINESE\}\s+"无法卸载！"/.test(
      nsisSimpChineseLanguage,
    ) &&
    /LangString\s+deleteAppData\s+\$\{LANG_SIMPCHINESE\}\s+"删除应用数据"/.test(
      nsisSimpChineseLanguage,
    ) &&
    !/LANG_ENGLISH|Uninstall \$\{PRODUCTNAME\}|Unable to uninstall|Delete the application data/.test(
      nsisSimpChineseLanguage,
    ),
  "expected NSIS to use SimpChinese and custom Chinese strings for Tauri maintenance/uninstall prompts",
);

expectContract(
  "NSIS driver hook exists",
  existsSync(vbCableHookPath),
  "expected scripts/vb-cable-driver-install.nsh",
);

expectContract(
  "VB-CABLE install helper exists",
  existsSync(vbCableInstallScriptPath),
  "expected scripts/install-vb-cable-drivers.ps1",
);

expectContract(
  "VB-CABLE uninstall helper exists",
  existsSync(vbCableUninstallScriptPath),
  "expected scripts/uninstall-vb-cable-drivers.ps1",
);

expectContract(
  "drivers install before app files",
  /!macro\s+NSIS_HOOK_PREINSTALL/.test(vbCableHook) &&
    !/NSIS_HOOK_POSTINSTALL/.test(vbCableHook),
  "expected VB-CABLE installation in NSIS_HOOK_PREINSTALL, before Tauri copies the main binary",
);

expectContract(
  "VB-CABLE package embedded from build preflight path",
  /File\s+"\/oname=\$PLUGINSDIR\\VB-CABLE\.zip"\s+"\$%XINGYI_VBCABLE_ZIP%"/.test(
    vbCableHook,
  ) &&
    /File\s+"\/oname=\$PLUGINSDIR\\install-vb-cable-drivers\.ps1"\s+"\$%XINGYI_VBCABLE_INSTALL_SCRIPT%"/.test(
      vbCableHook,
    ) &&
    /powershell\.exe[\s\S]*-NonInteractive[\s\S]*install-vb-cable-drivers\.ps1/.test(
      vbCableHook,
    ),
  "expected the hook to extract VB-CABLE.zip and launch the silent helper from the NSIS plugin directory",
);

expectContract(
  "VB-CABLE drivers uninstall with app uninstall",
  /Var\s+XingyiVbCableUninstallNeedsReboot/.test(vbCableHook) &&
    /!macro\s+NSIS_HOOK_PREUNINSTALL/.test(vbCableHook) &&
    /!macro\s+NSIS_HOOK_POSTUNINSTALL/.test(vbCableHook) &&
    /File\s+"\/oname=\$PLUGINSDIR\\uninstall-vb-cable-drivers\.ps1"\s+"\$%XINGYI_VBCABLE_UNINSTALL_SCRIPT%"/.test(
      vbCablePreUninstallHook,
    ) &&
    /powershell\.exe[\s\S]*-NonInteractive[\s\S]*uninstall-vb-cable-drivers\.ps1/.test(
      vbCablePreUninstallHook,
    ) &&
    /驱动卸载后需要重启/.test(vbCablePreUninstallHook) &&
    /StrCpy\s+\$XingyiVbCableUninstallNeedsReboot\s+1/.test(
      vbCablePreUninstallHook,
    ) &&
    /请手动重启 Windows/.test(vbCablePostUninstallHook) &&
    !/SetRebootFlag\s+true/.test(vbCablePreUninstallHook) &&
    !/Restart-Computer|shutdown\.exe|SetRebootFlag\s+false/.test(vbCableHook),
  "expected NSIS uninstall to remove VB-CABLE A/B drivers by default, show a manual restart notice after uninstall, and never restart Windows automatically",
);

expectContract(
  "installer driver prompts are Chinese and generic",
  !/VB-CABLE|VB-Audio/i.test(vbCableHookUserVisibleText) &&
    /驱动已安装/.test(vbCableHookUserVisibleText) &&
    /立即重启/.test(vbCableHookUserVisibleText) &&
    /稍后重启/.test(vbCableHookUserVisibleText) &&
    /驱动安装失败/.test(vbCableHookUserVisibleText) &&
    /驱动卸载失败/.test(vbCableHookUserVisibleText) &&
    /驱动已卸载/.test(vbCableHookUserVisibleText) &&
    /请手动重启 Windows/.test(vbCableHookUserVisibleText),
  "expected installer-visible driver prompts to be Chinese, generic, and not mention VB-CABLE",
);

expectContract(
  "drivers are skipped by stable A and B hardware IDs",
    /Test-VbCableDriversInstalled/.test(vbCableInstallScript) &&
    /Test-DriverHardwareIdInstalled/.test(vbCableInstallScript) &&
    /RequiredDriverHardwareIds\s*=\s*@\("VBAudioVACAWDM",\s*"VBAudioVACBWDM"\)/.test(
      vbCableInstallScript,
    ) &&
    /Get-CimInstance[\s\S]*Win32_PnPEntity[\s\S]*HardwareID/.test(
      vbCableInstallScript,
    ) &&
    /Test-VbCableDriversInstalled[\s\S]*Driver is already installed[\s\S]*SkipInstall/.test(
      vbCableInstallScript,
    ) &&
    /OrdinalIgnoreCase/.test(vbCableInstallScript) &&
    !/CurrentControlSet\\Services/.test(vbCableInstallScript) &&
    !/VBAudioVACAMME/.test(vbCableInstallScript) &&
    !/VBAudioVACBMME/.test(vbCableInstallScript),
  "expected the helper to skip driver installation by PnP hardware IDs without probing localized audio device names",
);

expectContract(
  "driver install helper does not probe localized audio device names",
  !/Test-VbCableAudioDevicesInstalled/.test(vbCableInstallScript) &&
    !/Get-InstalledAudioDeviceNames/.test(vbCableInstallScript) &&
    !/Win32_SoundDevice/.test(vbCableInstallScript) &&
    !/RequiredAudioDeviceNameFragmentGroups/.test(vbCableInstallScript),
  "expected the helper to avoid audio device name checks; runtime readiness is handled through native PnP parent links",
);

expectContract(
  "A and B drivers install silently",
  /VB-CABLE\.zip/.test(vbCableInstallScript) &&
    /tar\.exe[\s\S]*-xf/.test(vbCableInstallScript) &&
    /SetupDiGetINFClass/.test(vbCableInstallScript) &&
    /SetupDiCreateDeviceInfo/.test(vbCableInstallScript) &&
    /SetupDiSetDeviceRegistryProperty/.test(vbCableInstallScript) &&
    /DIF_REGISTERDEVICE/.test(vbCableInstallScript) &&
    /UpdateDriverForPlugAndPlayDevices/.test(vbCableInstallScript) &&
    /INSTALLFLAG_NONINTERACTIVE/.test(vbCableInstallScript) &&
    /className\.ToString\(\)/.test(vbCableInstallScript) &&
    !/MediaClassGuid/.test(vbCableInstallScript) &&
    /vbMmeCablea64_win7\.inf/.test(vbCableInstallScript) &&
    /vbMmeCableb64_win7\.inf/.test(vbCableInstallScript) &&
    /VBAudioVACAWDM/.test(vbCableInstallScript) &&
    /VBAudioVACBWDM/.test(vbCableInstallScript) &&
    !/VBCABLE_Setup/.test(vbCableInstallScript),
  "expected silent SetupAPI installation of both drivers without launching vendor setup UI",
);

expectContract(
  "root device display name is read from INF DeviceName",
  /function\s+Get-InfStringValue/.test(vbCableInstallScript) &&
    /Get-InfStringValue[\s\S]*-Name\s+"DeviceName"/.test(vbCableInstallScript) &&
    /InstallRootEnumeratedDriver\(\s*\$HardwareId,\s*\$InfPath,\s*\$DisplayName\s*\)/.test(
      vbCableInstallScript,
    ) &&
    !/-DisplayName\s+"VB-Audio Cable A"/.test(vbCableInstallScript) &&
    !/-DisplayName\s+"VB-Audio Cable B"/.test(vbCableInstallScript),
  "expected SetupAPI root device DisplayName to come from the INF DeviceName string instead of hard-coded script values",
);

expectContract(
  "root device hardware IDs are written as Unicode multi-string values",
  /\[DllImport\("setupapi\.dll",\s*CharSet\s*=\s*CharSet\.Unicode,\s*SetLastError\s*=\s*true\)\]\s*private\s+static\s+extern\s+bool\s+SetupDiSetDeviceRegistryProperty/.test(
    vbCableInstallScript,
  ) && /Encoding\.Unicode\.GetBytes\(hardwareId \+ "\\0\\0"\)/.test(vbCableInstallScript),
  "expected SetupDiSetDeviceRegistryProperty to use the Unicode API when writing UTF-16 REG_MULTI_SZ hardware IDs",
);

expectContract(
  "driver install requests reboot without requiring immediate audio endpoints",
  !/Assert-VbCableAudioDevicesInstalled/.test(vbCableInstallScript) &&
    /Install-VbCableDriver[\s\S]*VBAudioVACAWDM[\s\S]*Install-VbCableDriver[\s\S]*VBAudioVACBWDM[\s\S]*\$script:AnyDriverInstalled[\s\S]*exit\s+3010/.test(
      vbCableInstallScript,
    ),
  "expected the helper to finish with a reboot request after SetupAPI succeeds without requiring immediate audio endpoints",
);

expectContract(
  "driver reboot request is propagated",
  /\$script:AnyDriverInstalled[\s\S]*exit\s+3010/.test(vbCableInstallScript) &&
    /no changes were made[\s\S]*exit\s+0/.test(vbCableInstallScript) &&
    /SetRebootFlag\s+true/.test(vbCableHook),
  "expected driver installs, and only driver installs, to request reboot through the NSIS installer",
);

expectContract(
  "finish page hides launch option when drivers were installed",
  /SetRebootFlag\s+true/.test(vbCableHook) &&
    /MUI_FINISHPAGE_TEXT_REBOOT/.test(vbCableHook) &&
    /MUI_FINISHPAGE_TEXT_REBOOTNOW/.test(vbCableHook) &&
    /MUI_FINISHPAGE_TEXT_REBOOTLATER/.test(vbCableHook) &&
    !/MUI_FINISHPAGE_NOREBOOTSUPPORT/.test(vbCableHook) &&
    /MUI_FINISHPAGE_RUN/.test(vbCableHook) === false,
  "expected the hook to rely on MUI reboot finish mode, which suppresses the launch checkbox after driver installation",
);

expectContract(
  "restart prompt says drivers need reboot to take effect",
  /驱动已安装/.test(vbCableHookUserVisibleText) &&
    /重启 Windows/.test(vbCableHookUserVisibleText) &&
    /驱动生效/.test(vbCableHookUserVisibleText) &&
    !/VB-CABLE|VB-Audio/i.test(vbCableHookUserVisibleText),
  "expected the finish page reboot text to explain in Chinese that driver changes need restart to take effect without naming VB-CABLE",
);

expectContract(
  "driver failures abort installer before app copy",
  /Abort/.test(vbCableHook) &&
    /驱动安装失败/.test(vbCableHook) &&
    /throw/.test(vbCableInstallScript),
  "expected failed driver installation to abort before the main app is copied",
);

expectContract(
  "A and B drivers uninstall safely",
  /Win32_PnPEntity/.test(vbCableUninstallScript) &&
    /Win32_PnPSignedDriver/.test(vbCableUninstallScript) &&
    /VBAudioVACAWDM/.test(vbCableUninstallScript) &&
    /VBAudioVACBWDM/.test(vbCableUninstallScript) &&
    /VB-CABLE A/.test(vbCableUninstallScript) &&
    /VB-Audio Cable A/.test(vbCableUninstallScript) &&
    /VB-CABLE B/.test(vbCableUninstallScript) &&
    /VB-Audio Cable B/.test(vbCableUninstallScript) &&
    /vbMmeCablea64_win7\.inf/i.test(vbCableUninstallScript) &&
    /vbMmeCableb64_win7\.inf/i.test(vbCableUninstallScript) &&
    /pnputil\.exe[\s\S]*\/remove-device/.test(vbCableUninstallScript) &&
    /pnputil\.exe[\s\S]*\/delete-driver[\s\S]*\/uninstall[\s\S]*\/force/.test(
      vbCableUninstallScript,
    ) &&
    /\bexit\s+3010\b/.test(vbCableUninstallScript) &&
    !/\/reboot|Restart-Computer|shutdown\.exe/i.test(vbCableUninstallScript),
  "expected uninstall helper to remove only VB-CABLE A/B devices and driver packages, request reboot by exit code, and never reboot automatically",
);

expectContract(
  "both driver package inputs are validated",
  /Assert-FileExists[\s\S]*vbMmeCablea64_win7\.inf/.test(
    vbCableInstallScript,
  ) &&
    /Assert-FileExists[\s\S]*vbMmeCableb64_win7\.inf/.test(vbCableInstallScript),
  "expected the helper to validate A and B INF files before installing",
);

if (existsSync(generatedNsisPath)) {
  expectContract(
    "generated NSIS contains maintenance uninstall exit patch",
    /User selected uninstall-only for the same installed version/.test(
      generatedNsis,
    ) &&
      /\$ReinstallPageCheck\s*=\s*2/.test(generatedNsis) &&
      /\$R0\s*=\s*0/.test(generatedNsis) &&
      /Quit/.test(generatedNsis),
    "expected the generated installer.nsi to quit after same-version uninstall-only maintenance flow",
  );

  expectContract(
    "generated NSIS uses Simplified Chinese language",
    /!insertmacro\s+MUI_LANGUAGE\s+"SimpChinese"/.test(generatedNsis) &&
      /SimpChinese\.nsh/.test(generatedNsis) &&
      !/!insertmacro\s+MUI_LANGUAGE\s+"English"/.test(generatedNsis) &&
      !/English\.nsh/.test(generatedNsis),
    "expected generated installer.nsi to use SimpChinese instead of English",
  );
}

if (failures.length > 0) {
  console.error("Windows build script contract failed:");
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log("Windows build script contract passed.");
