//! The daemon's web UI: Spore's own frontend, served from the binary, whose Tauri commands arrive over HTTP
//! (src/lib/daemon.ts is the other end). One password; a session lasts until the daemon restarts.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt, stream};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite;
use tower_http::services::ServeFile;

use super::{Daemon, err, log, random_hex};
use crate::scanner::TrackMetadata;
use crate::{contract_pointer, notes};

const COOKIE: &str = "spore_session";
/// A library is thousands of tracks, a few hundred bytes each.
const MAX_BODY: usize = 64 * 1024 * 1024;
/// The transfers go to the browser at most this often.
const TRANSFERS_EVERY: Duration = Duration::from_millis(400);
/// The app's, without Tauri's own schemes.
const CSP: &str = "default-src 'self' 'unsafe-inline'; connect-src 'self' https: wss:; media-src 'self' blob: data: https: http:; img-src 'self' blob: data:; frame-ancestors 'none'";
const NOT_BUILT: &str = "<!doctype html><title>Spore</title><p>This Spore was built without its frontend: build it with <code>npm run tauri build</code>.";

pub struct Web {
    listener: tokio::net::TcpListener,
    password: [u8; 32],
    session: String,
}

struct Site {
    daemon: Arc<Daemon>,
    context: tauri::Context,
    password: [u8; 32],
    session: String,
    /// Held while a password is checked: guesses take a second each, however many come at once.
    login: tokio::sync::Mutex<()>,
}

pub async fn bind(address: &str, password: &str) -> Result<Web, String> {
    let listener = tokio::net::TcpListener::bind(address).await.map_err(|e| format!("web_listen {address}: {e}"))?;
    let address = listener.local_addr().map_err(err)?;
    log!("web UI on http://{address}");
    if !address.ip().is_loopback() {
        log!("WARNING: it's plain HTTP and not on loopback, so the password can be read on the way. Put a TLS proxy in front");
    }
    Ok(Web { listener, password: Sha256::digest(password).into(), session: random_hex()? })
}

/// Compares in constant time.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether a request carries the session, from a page of our own: the cookie is SameSite=Strict, but "same site"
/// spans ports, and another server on this machine isn't us.
fn authorized(headers: &HeaderMap, session: &str) -> bool {
    let cookies = headers.get_all(header::COOKIE).iter().filter_map(|c| c.to_str().ok()).flat_map(|c| c.split(';'));
    let mut ours = cookies.filter_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='));
    ours.any(|c| same(c.as_bytes(), session.as_bytes())) && own_origin(headers)
}

fn own_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else { return true };
    let origin = origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, host)| host);
    // Behind a proxy that changes Host, X-Forwarded-Host has the one the browser used; a page can't set either.
    let host = |name: header::HeaderName| headers.get(name).and_then(|h| h.to_str().ok());
    origin.is_some() && (origin == host(header::HOST) || origin == host(header::HeaderName::from_static("x-forwarded-host")))
}

impl Web {
    pub async fn serve(self, daemon: Arc<Daemon>) -> Result<(), String> {
        let site = Arc::new(Site { daemon, context: crate::context(), password: self.password, session: self.session, login: Default::default() });
        let api = Router::new()
            .route("/api/session", get(async || StatusCode::NO_CONTENT))
            .route("/api/invoke/{command}", post(invoke))
            .route("/api/transfers", get(transfers))
            .route("/api/file", get(file))
            .route("/api/freenet", get(freenet))
            .route_layer(axum::middleware::from_fn_with_state(site.clone(), async |State(site): State<Arc<Site>>, request: Request, next: Next| {
                if authorized(request.headers(), &site.session) { next.run(request).await } else { StatusCode::UNAUTHORIZED.into_response() }
            }));
        let app = api.route("/api/login", post(login)).fallback(asset).layer(DefaultBodyLimit::max(MAX_BODY)).with_state(site);
        axum::serve(self.listener, app).await.map_err(err)
    }
}

async fn asset(State(site): State<Arc<Site>>, uri: Uri) -> Response {
    let path = if uri.path() == "/" { "/index.html" } else { uri.path() };
    let Some(file) = site.context.assets().get(&path.into()) else {
        return if path == "/index.html" { Html(NOT_BUILT).into_response() } else { StatusCode::NOT_FOUND.into_response() };
    };
    let mime = tauri::utils::mime_type::MimeType::parse(&file, path);
    // Everything but the page has its hash in its name.
    let cache = if path.starts_with("/assets/") { "max-age=31536000, immutable" } else { "no-cache" };
    let headers = [
        (header::CONTENT_TYPE, mime.as_str()),
        (header::CACHE_CONTROL, cache),
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (headers, file.into_owned()).into_response()
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

async fn login(State(site): State<Arc<Site>>, headers: HeaderMap, Json(login): Json<Login>) -> Response {
    let _one = site.login.lock().await;
    let given: [u8; 32] = Sha256::digest(login.password).into();
    if !own_origin(&headers) || !same(&given, &site.password) {
        log!("a web login with the wrong password");
        tokio::time::sleep(Duration::from_secs(1)).await;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cookie = format!("{COOKIE}={}; HttpOnly; SameSite=Strict; Path=/", site.session);
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
}

/// A command's arguments, named as the frontend names them.
fn args<T: DeserializeOwned>(body: &[u8]) -> Result<T, String> {
    serde_json::from_slice(body).map_err(|e| format!("bad arguments: {e}"))
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Folder {
    folder_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrackPath {
    track_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoteFile {
    file_path: String,
    content: String,
}

#[derive(Deserialize)]
struct Tags {
    payload: crate::scanner::UpdateTagPayload,
}

#[derive(Deserialize)]
struct Pointer {
    params: Vec<u8>,
    state: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wanted {
    id: String,
    peer_id: String,
    peer_user: String,
    track: TrackMetadata,
}

async fn invoke(State(site): State<Arc<Site>>, Path(command): Path<String>, body: Bytes) -> Response {
    if command == "scan_music_folder" {
        return scan(site, &body);
    }
    match run(&site.daemon, &command, &body).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn run(daemon: &Arc<Daemon>, command: &str, body: &[u8]) -> Result<Value, String> {
    fn value(v: impl serde::Serialize) -> Result<Value, String> {
        serde_json::to_value(v).map_err(err)
    }
    match command {
        "daemon_info" => {
            let config = daemon.config();
            value(json!({
                "peerId": daemon.peer_id, "username": config.username, "folders": config.folders, "downloadDir": daemon.download_dir,
                "freenetUrl": config.freenet_url, "libp2p": config.libp2p, "configFile": daemon.config_file,
            }))
        }
        "daemon_remove_folder" => {
            daemon.change_folders(&args::<Folder>(body)?.folder_path, false, |_, _| {}).await?;
            value(daemon.tracks())
        }
        "daemon_publish" => value(daemon.publish_catalog().await?),
        "daemon_download" => {
            let w: Wanted = args(body)?;
            daemon.download(w.id, w.peer_id, &w.peer_user, w.track, 0);
            Ok(Value::Null)
        }
        "daemon_retry" => {
            daemon.retry(&args::<Id>(body)?.id);
            Ok(Value::Null)
        }
        "daemon_cancel" => {
            daemon.cancel(&args::<Id>(body)?.id).await;
            Ok(Value::Null)
        }
        "daemon_clear_finished" => {
            daemon.p2p.clear_finished();
            Ok(Value::Null)
        }
        // The app's own commands.
        "load_library" => value(daemon.tracks()),
        "get_default_download_dir" => value(&daemon.download_dir),
        "save_track_tags" => value(daemon.save_tags(args::<Tags>(body)?.payload).await?),
        "read_track_notes" => {
            let path = daemon.shared_path(&args::<TrackPath>(body)?.track_path)?;
            value(crate::blocking(move || notes::read_track_notes(&path)).await?)
        }
        "save_note_file" => {
            let NoteFile { file_path, content } = args(body)?;
            let path = PathBuf::from(file_path);
            // Notes sit next to shared files, nowhere else.
            if !daemon.library().iter().any(|s| std::path::Path::new(&s.track.path).parent() == path.parent()) {
                return Err(format!("{} is not in a shared folder", path.display()));
            }
            crate::blocking(move || notes::save_note_file(&path, &content)).await?;
            Ok(Value::Null)
        }
        "verify_contract_pointer" => {
            let Pointer { params, state } = args(body)?;
            value(contract_pointer::verify(&params, &state)?)
        }
        _ => Err(format!("{command} is not available in the daemon")),
    }
}

/// Shares a folder and scans it. Answers with a line of JSON per step: `{"progress":[done,total]}`, then
/// `{"ok":[the whole library]}` or `{"err":"…"}`.
fn scan(site: Arc<Site>, body: &[u8]) -> Response {
    let folder = match args::<Folder>(body) {
        Ok(folder) => folder.folder_path,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    let (tx, rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut last: Option<std::time::Instant> = None;
        let progress = tx.clone();
        let on_progress = move |done: usize, total: usize| {
            if done == total || last.is_none_or(|t| t.elapsed().as_millis() >= 100) {
                last = Some(std::time::Instant::now());
                let _ = progress.send(json!({ "progress": [done, total] }));
            }
        };
        let result = site.daemon.change_folders(&folder, true, on_progress).await;
        let _ = tx.send(match result {
            Ok(()) => json!({ "ok": site.daemon.tracks() }),
            Err(e) => json!({ "err": e }),
        });
    });
    let lines = stream::unfold(rx, async |mut rx| rx.recv().await.map(|line| (Ok::<_, Infallible>(format!("{line}\n")), rx)));
    ([(header::CONTENT_TYPE, "application/x-ndjson")], Body::from_stream(lines)).into_response()
}

/// The transfers list, whenever it changes.
async fn transfers(State(site): State<Arc<Site>>) -> impl IntoResponse {
    let mut changed = site.daemon.p2p.changed.subscribe();
    changed.mark_changed();
    let events = stream::unfold((site, changed), async |(site, mut changed)| {
        changed.changed().await.ok()?;
        let event = Event::default().json_data(site.daemon.p2p.transfers()).ok()?;
        Some((event, (site, changed)))
    });
    let events = events.then(async |event| {
        tokio::time::sleep(TRANSFERS_EVERY).await;
        Ok::<_, Infallible>(event)
    });
    Sse::new(events).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
struct FilePath {
    path: String,
}

/// A shared or downloaded file, for the player (which asks for ranges).
async fn file(State(site): State<Arc<Site>>, Query(FilePath { path }): Query<FilePath>, request: Request) -> Response {
    let downloaded = || site.daemon.p2p.transfers().iter().any(|t| t.local_path.as_ref() == Some(&path));
    if site.daemon.shared_path(&path).is_err() && !downloaded() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(response) = ServeFile::new(&path).try_call(request).await else { return StatusCode::NOT_FOUND.into_response() };
    let mut response = response.map(Body::new);
    // A peer chose this file's name and content: opened as a page, it mustn't act as ours.
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    response.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

/// The Freenet node's WebSocket, for what the page does itself: search, chat, radio rooms.
async fn freenet(State(site): State<Arc<Site>>, RawQuery(query): RawQuery, ws: WebSocketUpgrade) -> Response {
    let url = site.daemon.config().freenet_url;
    let url = match query {
        Some(query) => format!("{url}{}{query}", if url.contains('?') { '&' } else { '?' }),
        None => url,
    };
    // Connected first: a node that's down has to look down to the page.
    let node = match tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(url)).await {
        Ok(Ok((node, _))) => node,
        _ => return StatusCode::BAD_GATEWAY.into_response(),
    };
    ws.on_upgrade(|page| relay(page, node))
}

async fn relay(page: WebSocket, node: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>) {
    let (mut to_page, mut from_page) = page.split();
    let (mut to_node, mut from_node) = node.split();
    let up = async {
        while let Some(Ok(message)) = from_page.next().await {
            let message = match message {
                Message::Text(t) => tungstenite::Message::Text(t.as_str().into()),
                Message::Binary(b) => tungstenite::Message::Binary(b),
                Message::Close(_) => break,
                _ => continue,
            };
            if to_node.send(message).await.is_err() {
                break;
            }
        }
    };
    let down = async {
        while let Some(Ok(message)) = from_node.next().await {
            let message = match message {
                tungstenite::Message::Text(t) => Message::Text(t.as_str().into()),
                tungstenite::Message::Binary(b) => Message::Binary(b),
                tungstenite::Message::Close(_) => break,
                _ => continue,
            };
            if to_page.send(message).await.is_err() {
                break;
            }
        }
    };
    // Either side ending ends both: dropping the halves closes the sockets.
    tokio::select! { _ = up => {}, _ = down => {} }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (header::HeaderName::from_static(k), v.parse().unwrap())).collect()
    }

    #[test]
    fn a_session_needs_the_cookie_and_our_own_origin() {
        let ok = |pairs: &[(&'static str, &str)]| authorized(&headers(pairs), "secret");
        assert!(ok(&[("cookie", "a=b; spore_session=secret")]));
        assert!(ok(&[("cookie", "spore_session=secret"), ("host", "h:1"), ("origin", "http://h:1")]));
        assert!(ok(&[("cookie", "spore_session=secret"), ("host", "inner"), ("x-forwarded-host", "h"), ("origin", "https://h")]));
        for bad in [
            &[][..],
            &[("cookie", "spore_session=")],
            &[("cookie", "spore_session=secre")],
            &[("cookie", "xspore_session=secret")],
            &[("cookie", "spore_session=secret"), ("host", "h:1"), ("origin", "http://h:2")],
            &[("cookie", "spore_session=secret"), ("host", "h:1"), ("origin", "null")],
        ] {
            assert!(!ok(bad), "{bad:?}");
        }
    }
}
