use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{rejection::JsonRejection, DefaultBodyLimit, State},
    http::{header, StatusCode},
    response::Response,
    routing::post,
    Json, Router,
};
use futures_util::StreamExt;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::Deserialize;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    sync::Semaphore,
    time::timeout,
};
use tokio_util::io::ReaderStream;

use crate::{
    api_error::ApiError,
    video_download_api::{output_error, VideoDownloadApi},
    youtube_music::valid_video_id,
};

const MAX_DOWNLOADS: usize = 8;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(75);
const FILENAME_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'.');

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadRequest {
    track: TrackSelection,
}

#[derive(Deserialize)]
struct TrackSelection {
    id: String,
    title: Option<String>,
}

struct Downloads {
    slots: Arc<Semaphore>,
    provider: VideoDownloadApi,
}

pub fn router(provider: VideoDownloadApi) -> Router {
    Router::new()
        .route(
            "/v1/download",
            post(download_mp3).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .with_state(Arc::new(Downloads {
            slots: Arc::new(Semaphore::new(MAX_DOWNLOADS)),
            provider,
        }))
}

async fn download_mp3(
    State(downloads): State<Arc<Downloads>>,
    body: Result<Json<DownloadRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) =
        body.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    if !valid_video_id(&request.track.id) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The track.id field must contain a YouTube video ID.",
        ));
    }

    let permit = Arc::clone(&downloads.slots)
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many concurrent downloads.",
            )
        })?;
    let work_dir = tempfile::tempdir().map_err(output_error)?;
    let path = work_dir.path().join("track.mp3");
    timeout(
        DOWNLOAD_TIMEOUT,
        downloads.provider.download_mp3(&request.track.id, &path),
    )
    .await
    .map_err(|_| ApiError::new(StatusCode::GATEWAY_TIMEOUT, "MP3 preparation timed out."))??;

    let mut file = File::open(&path).await.map_err(output_error)?;
    let size = file.metadata().await.map_err(output_error)?.len();
    let mut signature = [0; 3];
    if size < 3 {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "The video download API returned an empty or truncated file.",
        ));
    }
    file.read_exact(&mut signature)
        .await
        .map_err(output_error)?;
    if signature != *b"ID3" && (signature[0] != 0xff || signature[1] & 0xe6 != 0xe2) {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "The video download API returned a file that is not MP3.",
        ));
    }
    file.rewind().await.map_err(output_error)?;

    let title: String = request
        .track
        .title
        .as_deref()
        .unwrap_or("track")
        .chars()
        .filter(|character| !character.is_control())
        .map(|character| {
            if matches!(character, '/' | '\\') {
                '_'
            } else {
                character
            }
        })
        .take(150)
        .collect();
    let title = title.trim();
    let filename = format!("{}.mp3", if title.is_empty() { "track" } else { title });
    let filename = utf8_percent_encode(&filename, FILENAME_ENCODE_SET);
    let disposition = format!("attachment; filename=\"track.mp3\"; filename*=UTF-8''{filename}");
    let stream = ReaderStream::new(file).map(move |chunk| {
        let _download = (&work_dir, &permit);
        chunk
    });
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_LENGTH, size)
        .header(header::ACCEPT_RANGES, "none")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(stream))
        .expect("MP3 response headers are valid"))
}
