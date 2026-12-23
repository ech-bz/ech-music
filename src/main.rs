mod api_error;
mod download;
mod video_download_api;
mod youtube_music;

use std::{env, error::Error, future::IntoFuture, net::IpAddr, process::Stdio, sync::Arc};

use axum::{
    extract::{rejection::QueryRejection, Query, State},
    http::{header, Method, StatusCode},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use tokio::process::Command;
use tower_http::cors::{AllowOrigin, CorsLayer};

use api_error::ApiError;
use video_download_api::VideoDownloadApi;
use youtube_music::{TrackList, YoutubeMusic};

const MAX_QUERY_LENGTH: usize = 200;

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let bind = env::var("ECH_MUSIC_BIND")
        .as_deref()
        .unwrap_or("127.0.0.1")
        .parse::<IpAddr>()?;
    let port = env::var("ECH_MUSIC_PORT")
        .as_deref()
        .unwrap_or("8731")
        .parse::<u16>()?;
    let catalogue = Arc::new(YoutubeMusic::from_env()?);
    let listener = tokio::net::TcpListener::bind((bind, port)).await?;
    let app = Router::new()
        .route("/v1/tracks", get(search_tracks))
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route("/readyz", get(ready))
        .with_state(catalogue)
        .merge(download::router(VideoDownloadApi::from_env()?))
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "API route not found.") })
        .method_not_allowed_fallback(|| async {
            ApiError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "This route does not support the requested method.",
            )
        })
        .layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::mirror_request())
                .allow_credentials(true)
                .allow_methods([Method::GET, Method::POST])
                .allow_headers([header::CONTENT_TYPE]),
        );

    let catalogue_process = env::var_os("ECH_MUSIC_CATALOGUE_SCRIPT")
        .map(|script| {
            Command::new("python3")
                .arg(script)
                .env_remove("ECH_MUSIC_DOWNLOAD_API_KEY")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .spawn()
        })
        .transpose()?;
    println!("ech-music: http://{}", listener.local_addr()?);
    let server = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal());
    if let Some(mut catalogue) = catalogue_process {
        tokio::select! {
            result = server.into_future() => {
                result?;
                catalogue.kill().await?;
            }
            status = catalogue.wait() => {
                return Err(format!("YouTube Music catalogue exited with {}", status?).into());
            }
        }
    } else {
        server.await?;
    }
    Ok(())
}

async fn search_tracks(
    State(catalogue): State<Arc<YoutubeMusic>>,
    params: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Json<Arc<TrackList>>, ApiError> {
    let Query(params) = params
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "The q parameter must be a string."))?;
    if params.q.trim().is_empty() || params.q.chars().count() > MAX_QUERY_LENGTH {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Enter a nonempty search query of up to 200 characters.",
        ));
    }
    catalogue.search(&params.q).await.map(Json)
}

async fn ready(State(catalogue): State<Arc<YoutubeMusic>>) -> Result<StatusCode, ApiError> {
    if catalogue.is_ready().await {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "The local ytmusicapi service is unavailable.",
        ))
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate()).expect("register SIGTERM handler");
        tokio::select! {
            _ = terminate.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
