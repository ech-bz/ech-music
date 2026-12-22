use std::{env, error::Error, fs, path::Path, time::Duration};

use futures_util::StreamExt;
use reqwest::{header, redirect::Policy, Client, Response, StatusCode, Url};
use serde::Deserialize;
use tokio::{fs::File, io::AsyncWriteExt, time::sleep};

use crate::api_error::ApiError;

const START_URL: &str = "https://p.savenow.to/api/v2/download";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

pub struct VideoDownloadApi {
    client: Client,
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Success {
    Flag(bool),
    Number(u8),
}

impl Success {
    fn ready(&self) -> bool {
        matches!(self, Self::Flag(true) | Self::Number(1))
    }
}

#[derive(Deserialize)]
struct Job {
    success: Option<Success>,
    progress_url: Option<String>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct Progress {
    progress: f64,
    success: Option<Success>,
    download_url: Option<String>,
    message: Option<String>,
    text: Option<String>,
}

impl VideoDownloadApi {
    pub fn from_env() -> Result<Self, Box<dyn Error>> {
        let key = match env::var_os("ECH_MUSIC_DOWNLOAD_API_KEY_FILE") {
            Some(path) => Some(fs::read_to_string(path)?),
            None => env::var("ECH_MUSIC_DOWNLOAD_API_KEY").ok(),
        }
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty());
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self { client, key })
    }

    pub async fn download_mp3(&self, id: &str, path: &Path) -> Result<(), ApiError> {
        let key = self.key.as_deref().ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "The video download API key is missing.",
            )
        })?;
        let video = format!("https://www.youtube.com/watch?v={id}");
        let submission = self
            .client
            .get(START_URL)
            .query(&[("url", video.as_str()), ("format", "mp3"), ("apikey", key)])
            .send()
            .await
            .map_err(request_error)?;
        let status = submission.status();
        let job = submission.json::<Job>().await;
        if !status.is_success() {
            return Err(
                if job.ok().and_then(|job| job.message).as_deref() == Some("Not enough balance") {
                    upstream_error("The video download API has insufficient balance.")
                } else {
                    upstream_error(format!("The video download API returned HTTP {status}."))
                },
            );
        }
        let job = job.map_err(request_error)?;
        if !job.success.as_ref().is_some_and(Success::ready) {
            return Err(upstream_error(
                "The video download API rejected the request.",
            ));
        }
        let progress_url = provider_url(job.progress_url.as_deref())?;
        if progress_url.host_str() != Some("p.savenow.to")
            || !matches!(
                progress_url.path(),
                "/api/progress" | "/api/v2/progress" | "/ajax/progress.php"
            )
        {
            return Err(upstream_error(
                "The video download API returned an invalid progress URL.",
            ));
        }
        loop {
            let progress = checked(
                self.client
                    .get(progress_url.clone())
                    .send()
                    .await
                    .map_err(request_error)?,
            )?
            .json::<Progress>()
            .await
            .map_err(request_error)?;
            if progress.progress >= 1000.0 {
                if !progress.success.as_ref().is_some_and(Success::ready) {
                    let reason: String = progress
                        .text
                        .or(progress.message)
                        .unwrap_or_else(|| {
                            "The video download API could not prepare the MP3.".into()
                        })
                        .replace(key, "[redacted]")
                        .chars()
                        .filter(|ch| !ch.is_control())
                        .take(350)
                        .collect();
                    return Err(upstream_error(reason));
                }
                let download_url = provider_url(progress.download_url.as_deref())?;
                return self.save_file(download_url, path).await;
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    async fn save_file(&self, url: Url, path: &Path) -> Result<(), ApiError> {
        let response = self.file_response(url).await?;
        if response
            .content_length()
            .is_some_and(|size| size > MAX_FILE_BYTES)
        {
            return Err(upstream_error("The MP3 exceeds the download size limit."));
        }
        let mut file = File::create(path).await.map_err(output_error)?;
        let mut stream = response.bytes_stream();
        let mut size = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(request_error)?;
            size += chunk.len() as u64;
            if size > MAX_FILE_BYTES {
                return Err(upstream_error("The MP3 exceeds the download size limit."));
            }
            file.write_all(&chunk).await.map_err(output_error)?;
        }
        file.flush().await.map_err(output_error)
    }

    async fn file_response(&self, mut url: Url) -> Result<Response, ApiError> {
        for _ in 0..=3 {
            let response = self
                .client
                .get(url.clone())
                .send()
                .await
                .map_err(request_error)?;
            if !response.status().is_redirection() {
                return checked(response);
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| url.join(location).ok());
            url = provider_url(location.as_ref().map(Url::as_str))?;
        }
        Err(upstream_error(
            "The video download API redirected the file too many times.",
        ))
    }
}

fn provider_url(value: Option<&str>) -> Result<Url, ApiError> {
    value
        .and_then(|value| Url::parse(value).ok())
        .filter(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port_or_known_default() == Some(443)
                && url
                    .host_str()
                    .is_some_and(|host| host == "savenow.to" || host.ends_with(".savenow.to"))
        })
        .ok_or_else(|| upstream_error("The video download API returned an invalid URL."))
}

fn checked(response: Response) -> Result<Response, ApiError> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(upstream_error(format!(
            "The video download API returned HTTP {}.",
            response.status()
        )))
    }
}

fn request_error(cause: reqwest::Error) -> ApiError {
    let timeout = cause.is_timeout();
    eprintln!("Video download API: {}", cause.without_url());
    if timeout {
        ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "The video download API did not respond in time.",
        )
    } else {
        upstream_error("The video download API request failed.")
    }
}

fn upstream_error(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, message)
}

pub fn output_error(cause: std::io::Error) -> ApiError {
    eprintln!("MP3 output: {cause}");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not prepare the MP3 response.",
    )
}
