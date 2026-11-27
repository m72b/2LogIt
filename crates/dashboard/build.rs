fn main() {
    // Only commands listed here are exposed to the app's ACL: tauri-build
    // generates `allow-<command>` / `deny-<command>` permissions for them, and
    // a command is callable from the page only if a capability grants it
    // (see capabilities/default.json).
    let attributes =
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
            "engine_status",
            "db_info",
            "list_devices",
            "list_sources",
            "list_categories",
            "list_subjects",
            "list_spans",
            "get_span",
            "get_totals",
            "set_subject_excluded",
            "get_settings",
            "set_settings",
            "initial_view",
            "autostart_status",
            "set_autostart",
            "fix_autostart_path",
            "start_engine",
            "stop_engine",
            "list_game_candidates",
            "answer_game_candidate",
            "mark_as_game",
            "unmark_game",
            "list_games",
            "games_daily",
            "get_games_settings",
            "set_games_settings",
            "gamelobby_status",
            "gamelobby_sync_now",
            "gamelobby_accept_changes",
            "media_daily",
            "media_sessions",
            "get_media_settings",
            "set_media_settings",
            "media_status",
        ]));
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}
