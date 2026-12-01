mod diagnostics;
mod export_import;
use tauri::Manager;
mod app_lock;
mod batch_import;
mod chat_memory;
mod chat_tools;
mod coros;
mod decision;
mod delete_everything;
mod fit_preview;
mod garmin;
mod investigation;
mod library_save;
mod library_secret;
mod local_model;
mod memory_page;
mod memory_update;
mod remote_model;
mod remote_settings;
mod secure_storage;
mod service_sync;
mod support;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let diagnostics = diagnostics::Diagnostics::new(app.path().app_log_dir().ok());
            diagnostics.record(
                0,
                diagnostics::Event::AppStarted {
                    app_version: env!("CARGO_PKG_VERSION"),
                    os: std::env::consts::OS,
                    arch: std::env::consts::ARCH,
                },
            );
            app.manage(diagnostics);
            local_model::warm_chat_model(app.handle().clone());
            service_sync::start_hourly_sync(app.handle().clone());
            memory_update::start_session_updates(app.handle().clone());
            Ok(())
        })
        .manage(fit_preview::PreviewState::default())
        .manage(library_save::LibraryState::default())
        .manage(batch_import::BatchCancellation::default())
        .manage(local_model::LocalModelState::default())
        .manage(investigation::TrainingChatState::default())
        .invoke_handler(tauri::generate_handler![
            app_lock::unlock_app,
            remote_settings::remote_model_status,
            remote_settings::save_remote_api_key,
            remote_settings::use_remote_model,
            remote_settings::use_local_model,
            remote_settings::remove_remote_api_key,
            secure_storage::secure_storage_status,
            secure_storage::save_service_login,
            secure_storage::remove_service_login,
            service_sync::sync_service,
            service_sync::sync_status,
            support::open_help_email,
            fit_preview::preview_fit_activity,
            library_save::save_preview_to_library,
            library_save::check_preview_in_library,
            investigation::training_chat,
            investigation::load_training_chat,
            investigation::investigate_recent_running,
            local_model::local_model_status,
            local_model::install_local_model,
            local_model::cancel_local_model_install,
            local_model::remove_local_model,
            batch_import::import_fit_files,
            batch_import::cancel_fit_import,
            export_import::import_export,
            delete_everything::delete_everything,
            memory_page::athlete_memory,
            memory_page::save_athlete_memory,
            memory_page::clear_athlete_memory
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                app.state::<local_model::LocalModelState>()
                    .release_for_exit();
            }
        });
}
