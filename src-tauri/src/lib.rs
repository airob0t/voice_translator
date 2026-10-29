#![forbid(unsafe_code)]

//! Tauri 2 application backend.

pub mod ipc;
pub mod logging;
pub mod session;
pub mod system_audio;

use tauri::Manager;

pub fn run() {
    logging::init();

    let system_audio_defaults = system_audio::SystemAudioDefaultsState::default();
    if let Err(err) = system_audio_defaults.restore_tracked() {
        tracing::warn!(
            error = %err,
            "failed to restore persisted system audio defaults on startup"
        );
    }

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_store::Builder::new().build())
        .manage(session::SessionManager::default())
        .manage(system_audio_defaults)
        .invoke_handler(tauri::generate_handler![
            ipc::list_input_devices,
            ipc::list_output_devices,
            ipc::start_session,
            ipc::stop_session,
            ipc::driver_status,
            ipc::configure_system_audio_translation,
            ipc::system_audio_restore_status,
            ipc::restore_system_audio_defaults,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| match event {
        tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => {
            let state = app_handle.state::<system_audio::SystemAudioDefaultsState>();
            if let Err(err) = state.restore_tracked() {
                tracing::warn!(error = %err, "failed to restore system audio defaults on exit");
            }
        }
        _ => {}
    });
}
