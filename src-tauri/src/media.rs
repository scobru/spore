//! Local tracks for the page's audio elements, on Linux. WebKitGTK gives media URLs to GStreamer, which has no
//! source for Tauri's `asset://`, so they come over HTTP from a loopback server instead.

use std::net::Ipv4Addr;

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, Request};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use tauri::Wry;
use tauri::plugin::{Builder, TauriPlugin};
use tower_http::services::ServeFile;

use crate::daemon::random_hex;

#[derive(Deserialize)]
struct FilePath {
    path: String,
}

async fn file(Query(FilePath { path }): Query<FilePath>, request: Request) -> Response {
    let Ok(response) = ServeFile::new(path).try_call(request).await else { return StatusCode::NOT_FOUND.into_response() };
    let mut response = response.map(Body::new);
    // The radio mixer reads its element through Web Audio, which gets silence without CORS.
    response.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    response
}

/// Any local program or web page can reach the port, so the path starts with a secret only our page is told.
fn router(secret: &str) -> Router {
    Router::new().route(&format!("/{secret}"), get(file))
}

/// Starts the server and tells the page its address (`window.__SPORE_MEDIA__`, see src/lib/trackUrl.ts).
pub fn plugin() -> Result<TauriPlugin<Wry>, String> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let secret = random_hex()?;
    let url = format!("http://{}/{secret}", listener.local_addr().map_err(|e| e.to_string())?);
    Ok(Builder::new("spore-media")
        .js_init_script(format!("window.__SPORE_MEDIA__ = {url:?};"))
        .setup(move |_, _| {
            tauri::async_runtime::spawn(async move {
                let listener = tokio::net::TcpListener::from_std(listener)?;
                axum::serve(listener, router(&secret)).await
            });
            Ok(())
        })
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn serves_ranges_only_with_the_secret() {
        let path = std::env::temp_dir().join(format!("spore-media-{}.wav", std::process::id()));
        std::fs::write(&path, b"0123456789").unwrap();
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router("secret")).await });
        let get = |key: &str, path: &std::path::Path| {
            let url = reqwest::Url::parse_with_params(&format!("{base}/{key}"), [("path", path.to_str().unwrap())]).unwrap();
            reqwest::Client::builder().no_proxy().build().unwrap().get(url).header("range", "bytes=2-4").send()
        };
        let part = get("secret", &path).await.unwrap();
        assert_eq!(part.status(), 206);
        assert_eq!(part.headers()["access-control-allow-origin"], "*");
        assert_eq!(part.text().await.unwrap(), "234");
        assert_eq!(get("guess", &path).await.unwrap().status(), 404);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(get("secret", &path).await.unwrap().status(), 404);
    }
}
