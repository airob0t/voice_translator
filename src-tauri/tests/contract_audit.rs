use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

fn collect_rs_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .is_some_and(|name| name == "target" || name == "node_modules")
        {
            continue;
        }
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn workspace_package_version(repo_root: &Path) -> String {
    let cargo = fs::read_to_string(repo_root.join("Cargo.toml")).expect("read Cargo.toml");
    let workspace_package = cargo
        .split("[workspace.package]")
        .nth(1)
        .and_then(|rest| rest.split("\n[").next())
        .expect("Cargo.toml [workspace.package] section");
    workspace_package
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "version").then(|| value.trim().trim_matches('"').to_string())
        })
        .expect("workspace package version")
}

fn json_file(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read json file"))
        .expect("parse json file")
}

#[test]
fn unsafe_blocks_are_isolated_to_platform_boundaries() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().expect("repo root");
    let mut files = Vec::new();
    collect_rs_files(&repo_root.join("crates"), &mut files);
    collect_rs_files(&repo_root.join("src-tauri"), &mut files);

    let mut offenders: Vec<String> = files
        .into_iter()
        .filter_map(|path| {
            let text = fs::read_to_string(&path).ok()?;
            let keyword = "unsafe";
            let needles = [
                format!("{keyword} {{"),
                format!("{keyword} fn"),
                format!("{keyword} impl"),
                format!("{keyword} trait"),
            ];
            let has_unsafe_block = needles.iter().any(|needle| text.contains(needle));
            has_unsafe_block.then(|| {
                path.strip_prefix(repo_root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
        })
        .collect();
    offenders.sort();

    assert_eq!(
        offenders,
        vec![
            "crates/macos-shm/src/audio_defaults.rs".to_string(),
            "crates/macos-shm/src/shm.rs".to_string(),
            "crates/windows-native/src/lib.rs".to_string(),
        ],
        "unsafe must remain isolated to platform API boundary files"
    );
}

#[test]
fn windows_runtime_paths_do_not_spawn_shell_processes() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ipc =
        fs::read_to_string(manifest_dir.join("src/ipc.rs")).expect("read src-tauri/src/ipc.rs");

    assert!(
        !ipc.contains("powershell.exe"),
        "runtime driver status must use native Windows APIs, not PowerShell"
    );
    assert!(
        !ipc.contains("Command::new(\"cmd\")"),
        "runtime browser opening must use native Windows APIs, not cmd.exe"
    );
}

#[test]
fn audio_crate_does_not_expose_removed_driver_status_helpers() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().expect("repo root");
    let audio = fs::read_to_string(repo_root.join("crates/audio/src/lib.rs"))
        .expect("read crates/audio/src/lib.rs");

    for removed_api in [
        "WindowsVirtualCableStatus",
        "windows_virtual_cable_status",
        "WINDOWS_REQUIRED_VIRTUAL_CABLE_INPUT_DEVICES",
        "WINDOWS_REQUIRED_VIRTUAL_CABLE_OUTPUT_DEVICES",
        "list_input_device_names",
        "list_output_device_names",
        "target_capture_format",
        "default_input_format",
        "resample_pcm16le_mono",
    ] {
        assert!(
            !audio.contains(removed_api),
            "removed audio API should not be present: {removed_api}"
        );
    }
}

#[test]
fn macos_bundle_declares_microphone_usage() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let info_plist = manifest_dir.join("Info.plist");
    let text = fs::read_to_string(&info_plist).expect("read src-tauri/Info.plist");

    assert!(
        text.contains("<key>NSMicrophoneUsageDescription</key>"),
        "macOS bundle must declare microphone usage so TCC can prompt instead of denying capture"
    );
    assert!(
        text.contains("星译需要访问麦克风"),
        "microphone usage description should explain why capture is required"
    );
    assert!(
        text.contains("读取星译虚拟音频"),
        "microphone usage description should cover system-audio translation through the virtual device"
    );

    let tauri_conf = fs::read_to_string(manifest_dir.join("tauri.conf.json"))
        .expect("read src-tauri/tauri.conf.json");
    assert!(
        tauri_conf.contains("\"infoPlist\": \"Info.plist\""),
        "tauri.conf.json should explicitly merge src-tauri/Info.plist into macOS bundles"
    );
}

#[test]
fn bundle_targets_are_limited_to_supported_desktop_platforms() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tauri_conf = json_file(&manifest_dir.join("tauri.conf.json"));
    assert_eq!(
        tauri_conf["bundle"]["targets"],
        serde_json::json!(["app", "dmg"]),
        "base Tauri bundle targets should only declare macOS artifacts; Linux targets are unsupported"
    );

    let windows_conf = json_file(&manifest_dir.join("tauri.windows.conf.json"));
    assert_eq!(
        windows_conf["bundle"]["targets"],
        serde_json::json!(["nsis", "msi"]),
        "Windows platform override should explicitly declare Windows installers"
    );
}

#[test]
fn release_version_is_synchronized_from_workspace_package() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().expect("repo root");
    let version = workspace_package_version(repo_root);

    let tauri_conf = json_file(&manifest_dir.join("tauri.conf.json"));
    assert_eq!(
        tauri_conf["version"].as_str(),
        Some(version.as_str()),
        "Tauri bundle version must match [workspace.package].version"
    );

    let package_json = json_file(&repo_root.join("ui/package.json"));
    assert_eq!(
        package_json["version"].as_str(),
        Some(version.as_str()),
        "UI package version must match [workspace.package].version"
    );
    assert_eq!(
        package_json["scripts"]["sync:versions"].as_str(),
        Some("node ../scripts/sync_versions.mjs"),
        "UI package should expose the version sync entrypoint"
    );
    assert_eq!(
        package_json["scripts"]["check:versions"].as_str(),
        Some("node ../scripts/sync_versions.mjs --check"),
        "UI package should expose the version drift check"
    );

    let sync_script = fs::read_to_string(repo_root.join("scripts/sync_versions.mjs"))
        .expect("read scripts/sync_versions.mjs");
    for required in [
        "Cargo.toml",
        "tauri.conf.json",
        "ui/package.json",
        "--check",
    ] {
        assert!(
            sync_script.contains(required),
            "version sync script should mention {required}"
        );
    }

    let macos_pkg = fs::read_to_string(repo_root.join("scripts/build_macos_pkg.sh"))
        .expect("read scripts/build_macos_pkg.sh");
    assert!(
        macos_pkg.contains("workspace_version_from_cargo_manifest"),
        "macOS packaging should read the workspace package version at build time"
    );
    assert!(
        !macos_pkg.contains("VERSION=\"0.1.0\"") && !macos_pkg.contains("VERSION='0.1.0'"),
        "macOS packaging must not hard-code the release version"
    );
}

#[test]
fn system_audio_defaults_are_cross_platform_and_restored_on_exit() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().expect("repo root");
    let ipc =
        fs::read_to_string(manifest_dir.join("src/ipc.rs")).expect("read src-tauri/src/ipc.rs");
    let system_audio = fs::read_to_string(manifest_dir.join("src/system_audio.rs"))
        .expect("read src-tauri/src/system_audio.rs");
    let app_lib =
        fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("read src-tauri/src/lib.rs");
    let ui_app =
        fs::read_to_string(repo_root.join("ui/src/App.svelte")).expect("read ui/src/App.svelte");
    let windows_native = fs::read_to_string(repo_root.join("crates/windows-native/src/lib.rs"))
        .expect("read crates/windows-native/src/lib.rs");

    assert!(
        ipc.contains("system_audio::configure_system_audio_translation")
            && ipc.contains("system_audio::restore_system_audio_defaults")
            && system_audio.contains("xingyi_windows_native::configure_system_audio_translation")
            && system_audio.contains("xingyi_windows_native::restore_system_audio_defaults"),
        "system-audio IPC must delegate to Windows native default-device APIs instead of returning unsupported"
    );
    assert!(
        windows_native.contains("SetDefaultEndpoint")
            && windows_native.contains("WINDOWS_CABLE_A_OUTPUT_DEVICE")
            && windows_native.contains("WINDOWS_CABLE_B_INPUT_DEVICE"),
        "Windows native layer must set default endpoints through PolicyConfig and target the matching VB-CABLE capture/render endpoints"
    );
    assert!(
        app_lib.contains("SystemAudioDefaultsState")
            && app_lib.contains("failed to restore persisted system audio defaults on startup")
            && app_lib.contains("RunEvent::ExitRequested")
            && app_lib.contains("restore_tracked"),
        "backend must track changed audio defaults and restore persisted snapshots on startup/exit"
    );
    assert!(
        system_audio.contains("SYSTEM_AUDIO_DEFAULTS_FILE")
            && system_audio.contains("persist_snapshot")
            && system_audio.contains("load_persisted_snapshot")
            && ipc.contains("system_audio_restore_status")
            && ui_app.contains("systemAudioRestoreStatus")
            && ui_app.contains("restoreSystemAudioDefaults()")
            && !ui_app.contains("restoreSystemAudioDefaults(snapshot)"),
        "system-audio restore state must be durable in the backend instead of renderer-memory-only"
    );
    assert!(
        !ui_app.contains("此功能本次仅支持 macOS") && !ui_app.contains("isMacos"),
        "system-audio toggle must be available on Windows too, not gated to macOS only"
    );
}

#[test]
fn restore_missing_original_audio_device_shows_manual_recovery_prompt() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().expect("repo root");
    let ui_app =
        fs::read_to_string(repo_root.join("ui/src/App.svelte")).expect("read ui/src/App.svelte");
    let macos_defaults =
        fs::read_to_string(repo_root.join("crates/macos-shm/src/audio_defaults.rs"))
            .expect("read macos audio defaults");
    let windows_native = fs::read_to_string(repo_root.join("crates/windows-native/src/lib.rs"))
        .expect("read windows native audio defaults");

    assert!(
        macos_defaults.contains("OriginalDeviceMissing")
            && macos_defaults.contains("ensure_original_device_exists"),
        "macOS restore must detect when the previously default device no longer exists"
    );
    assert!(
        windows_native.contains("original_default_device_missing_message")
            && windows_native.contains("missing_original_default_role"),
        "Windows restore must detect when a saved default endpoint is no longer active before restoring"
    );
    assert!(
        ui_app.contains("systemAudioRestoreAlertOpen")
            && ui_app.contains("恢复系统默认音频设备失败")
            && ui_app.contains("请手动修改要使用的设备"),
        "frontend must show a dedicated restore-failure dialog telling the user to manually pick the device"
    );
    assert!(
        !ui_app.contains("onCloseRequested")
            && !ui_app.contains("getCurrentWindow().close()")
            && !ui_app.contains("getCurrentWindow().destroy()"),
        "frontend must not block the native window close path; backend exit hooks handle close-time restoration"
    );
}

#[test]
fn webview_csp_is_enforced_with_separate_dev_override() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tauri_conf = json_file(&manifest_dir.join("tauri.conf.json"));
    let security = &tauri_conf["app"]["security"];

    // A null CSP ships the webview with no Content-Security-Policy at all.
    // Production builds must enforce a locked-down policy.
    let csp = security["csp"]
        .as_str()
        .expect("production CSP must be set (csp: null disables all webview CSP)");
    assert!(
        csp.contains("default-src 'self'"),
        "production CSP must default to 'self'"
    );
    assert!(
        !csp.contains("'unsafe-eval'"),
        "production CSP must not permit 'unsafe-eval'"
    );

    // A separate, looser devCsp keeps the Vite dev server / HMR working during
    // `tauri dev` without weakening the shipped policy.
    let dev_csp = security["devCsp"]
        .as_str()
        .expect("devCsp must be set so dev-server/HMR relaxations stay out of production");
    assert!(
        dev_csp.contains("ws://localhost"),
        "devCsp must permit the Vite HMR websocket"
    );
}
