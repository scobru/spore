mod contract_pointer;
mod daemon;
#[cfg(target_os = "linux")]
mod media;
mod notes;
mod rtc;
mod rtc_node;
mod scanner;
mod system_audio;
mod transfers;
mod ws_proxy;

use scanner::{rescan_folder, hash_file_blake3, update_track_tags, Scanned, TrackMetadata, UpdateTagPayload};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tauri::Manager;
use transfers::{
    cancel_download_part as cancel_part_impl, default_download_dir, finalize_download as finalize_impl,
    read_file_chunk as read_chunk_impl, split_chunk_request, write_file_chunk as write_chunk_impl,
};

/// Runs file-hashing work on the blocking thread pool so it never stalls the main (UI) thread.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("Background task failed: {}", e))?
}

/// Scans `folder`, reading only the files that are new or changed since the scans remembered in `cache`.
fn scan_with_cache(folder: &Path, cache: &Path, on_progress: impl FnMut(usize, usize)) -> Result<Vec<TrackMetadata>, String> {
    // Missing or unreadable: everything is read again.
    let mut known: HashMap<String, Scanned> = std::fs::read(cache)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<Scanned>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.track.path.clone(), s))
        .collect();
    let found = rescan_folder(folder, &known, on_progress)?;
    // Nothing found may be a drive that isn't mounted: keep what we know for when it's back.
    if !found.is_empty() {
        // Files of other folders stay; this one's are replaced, so deleted files go.
        known.retain(|path, _| !Path::new(path).starts_with(folder));
        let keep: Vec<&Scanned> = known.values().chain(found.iter().filter(|s| !s.track.blake3_hash.is_empty())).collect();
        if let Err(e) = serde_json::to_vec(&keep).map_err(|e| e.to_string()).and_then(|b| replace_file(cache, &b)) {
            eprintln!("[spore] the next scan will read every file again: {e}");
        }
    }
    Ok(found.into_iter().map(|s| s.track).collect())
}

/// `on_progress` receives `[done, total]` in files, at most every 100 ms: a big library has thousands of them.
#[tauri::command]
async fn scan_music_folder(
    app: tauri::AppHandle,
    folder_path: String,
    on_progress: tauri::ipc::Channel<(usize, usize)>,
) -> Result<Vec<TrackMetadata>, String> {
    let cache = library_path(&app)?.with_file_name("scan-cache.json");
    blocking(move || {
        let mut last: Option<std::time::Instant> = None;
        scan_with_cache(Path::new(&folder_path), &cache, |done, total| {
            if done == total || last.is_none_or(|t| t.elapsed().as_millis() >= 100) {
                last = Some(std::time::Instant::now());
                let _ = on_progress.send((done, total));
            }
        })
    })
    .await
}

#[tauri::command]
async fn compute_file_hash(file_path: String) -> Result<String, String> {
    blocking(move || hash_file_blake3(file_path)).await
}

#[tauri::command]
async fn save_track_tags(payload: UpdateTagPayload) -> Result<TrackMetadata, String> {
    blocking(move || update_track_tags(payload)).await
}

#[tauri::command]
async fn read_track_notes(track_path: String) -> Result<notes::TrackNotes, String> {
    blocking(move || notes::read_track_notes(std::path::Path::new(&track_path))).await
}

#[tauri::command]
async fn save_note_file(file_path: String, content: String) -> Result<(), String> {
    blocking(move || notes::save_note_file(std::path::Path::new(&file_path), &content)).await
}

/// The scanned library outgrows WebKit's ~5 MB localStorage quota, so it lives in a file instead.
fn library_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("No app data dir: {}", e))?;
    Ok(dir.join("library.json"))
}

/// Write then rename, so a crash mid-write can't leave a truncated file behind.
fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("Failed to write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("Failed to replace {}: {}", path.display(), e))
}

/// Returns the saved library, or `null` if none has been saved yet.
#[tauri::command]
async fn load_library(app: tauri::AppHandle) -> Result<Option<serde_json::Value>, String> {
    let path = library_path(&app)?;
    blocking(move || match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("Corrupt library file {}: {}", path.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Failed to read {}: {}", path.display(), e)),
    })
    .await
}

#[tauri::command]
async fn save_library(app: tauri::AppHandle, tracks: serde_json::Value) -> Result<(), String> {
    let path = library_path(&app)?;
    blocking(move || replace_file(&path, &serde_json::to_vec(&tracks).map_err(|e| e.to_string())?)).await
}

#[tauri::command]
fn get_default_download_dir() -> Result<String, String> {
    default_download_dir()
}

// Async on the blocking pool: a sync command runs on the main (UI) thread, once per 32 KB chunk.
#[tauri::command]
async fn read_file_chunk(file_path: String, offset: u64, length: usize) -> Result<tauri::ipc::Response, String> {
    // Raw bytes (an ArrayBuffer in the page): a Vec<u8> would go as a JSON array of numbers.
    blocking(move || read_chunk_impl(&file_path, offset, length))
        .await
        .map(tauri::ipc::Response::new)
}

#[tauri::command]
async fn write_file_chunk(request: tauri::ipc::Request<'_>) -> Result<String, String> {
    let tauri::ipc::InvokeBody::Raw(body) = request.body() else {
        return Err("write_file_chunk takes a binary body".into());
    };
    let (to, data) = split_chunk_request(body)?;
    let data = data.to_vec();
    blocking(move || write_chunk_impl(&to.dest_dir, &to.filename, to.offset, &data)).await
}

#[tauri::command]
async fn finalize_download(
    dest_dir: String,
    filename: String,
    expected_blake3: String,
) -> Result<String, String> {
    blocking(move || finalize_impl(&dest_dir, &filename, &expected_blake3)).await
}

#[tauri::command]
fn cancel_download_part(dest_dir: String, filename: String) -> Result<(), String> {
    cancel_part_impl(&dest_dir, &filename)
}

#[tauri::command]
fn get_freenet_proxy_ws_url(target_url: String) -> Result<String, String> {
    ws_proxy::get_proxy_ws_url(&target_url)
}

/// WebKitGTK setup for P2P and radio:
/// - WebRTC: switched off by default, so `RTCPeerConnection` doesn't exist. (Many WebKitGTK builds
///   also compile it out; then the Rust backend in rtc.rs takes over.) The window starts loading
///   before `setup` runs and WebKit decides which APIs a page gets at load time, so reload once.
/// - Microphone: wry only answers permission requests when given a handler, which Tauri doesn't
///   do, so WebKit denies `getUserMedia`. Grant audio-only capture (radio mic/line-in) and device
///   listing; camera and screen requests keep WebKit's default (deny).
/// The e2e harness's run (`SPORE_E2E=1`, e2e/): mock capture devices, and the page's test handle. Debug builds
/// only, so a release build never fakes its microphone whatever its environment says.
#[tauri::command]
fn e2e_mode() -> bool {
    cfg!(debug_assertions) && std::env::var("SPORE_E2E").is_ok_and(|v| v == "1")
}

#[cfg(target_os = "linux")]
fn configure_webkitgtk_media(webview: tauri::webview::PlatformWebview) {
    use webkit2gtk::glib::prelude::*;
    use webkit2gtk::{
        DeviceInfoPermissionRequest, PermissionRequestExt, SettingsExt, UserMediaPermissionRequest,
        UserMediaPermissionRequestExt, WebViewExt,
    };
    let view = webview.inner();

    view.connect_permission_request(|_, request| {
        let allowed = match request.downcast_ref::<UserMediaPermissionRequest>() {
            Some(media) => media.is_for_audio_device() && !media.is_for_video_device(),
            None => request.is::<DeviceInfoPermissionRequest>(),
        };
        if allowed {
            request.allow();
        }
        allowed // false: let WebKit apply its default
    });

    let Some(settings) = view.settings() else {
        eprintln!("[spore] WebKitGTK settings unavailable; WebRTC and media capture stay disabled");
        return;
    };
    if e2e_mode() {
        // The e2e harness: WebKit's mock microphone (a tone) instead of any real device.
        settings.set_enable_mock_capture_devices(true);
    }
    if settings.enables_webrtc() && settings.enables_media_stream() {
        return;
    }
    settings.set_enable_webrtc(true);
    settings.set_enable_media_stream(true);
    view.reload();
}

/// The app's config and embedded frontend. One place: each use of the macro embeds the frontend again.
fn context() -> tauri::Context {
    tauri::generate_context!()
}

fn start_logging() {
    // webrtc-rs logs through `tracing`; RUST_LOG overrides the default. It's held to errors by
    // default: it warns on every early ICE packet, which is routine.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,rtc=error")),
        )
        .with_writer(std::io::stderr)
        .init();
}

/// `spore --daemon [--config <file.toml>]`: no window and no display needed. Returns the exit code.
pub fn run_daemon(args: impl Iterator<Item = String>) -> i32 {
    start_logging();
    match daemon::run(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    start_logging();

    let builder = tauri::Builder::default();
    // A second launch (Radica's "Tune In on Spore" opening a spore:radio: link) hands its URL to the
    // running window instead of starting a second Spore. Must be the first plugin.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    }));
    #[cfg(target_os = "linux")]
    let builder = match media::plugin() {
        Ok(plugin) => builder.plugin(plugin),
        Err(e) => {
            eprintln!("[spore] local tracks won't play, their server didn't start: {e}");
            builder
        }
    };
    builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .manage(rtc::RtcState::default())
        .manage(rtc_node::RtcNodeState::default())
        .manage(system_audio::SystemAudioState::default())
        .setup(|app| {
            // Installers register spore: themselves; this also covers dev builds and AppImages.
            #[cfg(any(windows, target_os = "linux"))]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                if let Err(e) = app.deep_link().register_all() {
                    eprintln!("[spore] could not register spore: links: {e}");
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(window) = app.get_webview_window("main") {
                window.with_webview(configure_webkitgtk_media)?;
            }
            #[cfg(not(target_os = "linux"))]
            let _ = app;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            e2e_mode,
            scan_music_folder,
            compute_file_hash,
            save_track_tags,
            read_track_notes,
            save_note_file,
            load_library,
            save_library,
            get_default_download_dir,
            read_file_chunk,
            write_file_chunk,
            finalize_download,
            cancel_download_part,
            get_freenet_proxy_ws_url,
            rtc::rtc_new_peer,
            rtc::rtc_create_data_channel,
            rtc::rtc_create_offer,
            rtc::rtc_create_answer,
            rtc::rtc_set_remote_description,
            rtc::rtc_send,
            rtc::rtc_close_channel,
            rtc::rtc_close_peer,
            rtc::rtc_audio_source_new,
            rtc::rtc_add_audio_track,
            rtc::rtc_audio_push,
            rtc::rtc_audio_source_close,
            rtc_node::rtc_node_start,
            rtc_node::rtc_node_stop,
            rtc_node::rtc_node_check_update,
            rtc_node::rtc_node_update,
            rtc_node::rtc_node_graph_svg,
            rtc_node::rtc_node_addrs,
            rtc_node::rtc_node_open_admin,
            rtc_node::radio_encode_start,
            rtc_node::radio_encode,
            rtc_node::radio_encode_stop,
            rtc_node::radio_decode,
            rtc_node::radio_decode_reset,
            system_audio::system_audio_devices,
            system_audio::system_audio_start,
            system_audio::system_audio_stop,
            contract_pointer::verify_contract_pointer
        ])
        .build(context())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                app.state::<rtc_node::RtcNodeState>().kill();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scan_cache_outlives_a_restart_and_a_missing_drive() {
        let dir = std::env::temp_dir().join(format!("spore-scan-cache-{}", std::process::id()));
        let (music, other, cache) = (dir.join("music"), dir.join("other"), dir.join("data/scan-cache.json"));
        for (folder, names) in [(&music, &["same.txt", "changed.txt", "gone.txt"][..]), (&other, &["other.txt"])] {
            std::fs::create_dir_all(folder).unwrap();
            names.iter().for_each(|n| std::fs::write(folder.join(n), n).unwrap());
        }
        let scan = |folder: &Path| {
            let mut found: Vec<_> = scan_with_cache(folder, &cache, |_, _| {}).unwrap().into_iter().map(|t| (t.filename, t.title)).collect();
            found.sort();
            found
        };
        assert_eq!((scan(&music).len(), scan(&other).len()), (3, 1));
        // A marker in the cache file shows which files were taken from there.
        let mut saved: Vec<Scanned> = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        assert_eq!(saved.len(), 4, "scanning a folder keeps what is known of the others");
        saved.iter_mut().for_each(|s| s.track.title = "remembered".into());
        std::fs::write(&cache, serde_json::to_vec(&saved).unwrap()).unwrap();

        std::fs::rename(&music, dir.join("unmounted")).unwrap();
        assert!(scan(&music).is_empty());
        std::fs::rename(dir.join("unmounted"), &music).unwrap();
        std::fs::write(music.join("changed.txt"), "other content").unwrap();
        std::fs::remove_file(music.join("gone.txt")).unwrap();
        let expected = [("changed.txt".to_string(), "changed.txt".to_string()), ("same.txt".into(), "remembered".into())];
        assert_eq!(scan(&music), expected);
        let saved = std::fs::read_to_string(&cache).unwrap();
        assert!(!saved.contains("gone.txt") && saved.contains("other.txt"));

        std::fs::write(&cache, "{ broken").unwrap();
        assert_eq!(scan(&music)[1].1, "same.txt", "a broken cache is read as none");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
