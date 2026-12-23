use std::{
    collections::VecDeque,
    env,
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};

use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::{
    net::TcpStream,
    sync::Mutex,
    time::{sleep_until, timeout, Instant},
};

use crate::api_error::ApiError;

const REQUEST_INTERVAL: Duration = Duration::from_secs(1);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(15);
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const CACHE_LIMIT: usize = 128;

pub struct YoutubeMusic {
    client: Client,
    address: SocketAddrV4,
    search_url: String,
    state: Mutex<SearchState>,
}

struct SearchState {
    next_request: Instant,
    cache: VecDeque<CachedSearch>,
}

struct CachedSearch {
    key: String,
    expires: Instant,
    results: Arc<TrackList>,
}

#[derive(Serialize)]
struct SearchRequest<'a> {
    query: &'a str,
}

#[derive(Serialize)]
pub struct TrackList {
    items: Vec<Track>,
}

#[derive(Serialize)]
struct Track {
    id: String,
    title: String,
    artist: String,
    album: Option<String>,
    duration_ms: Option<u64>,
    thumbnail_url: Option<String>,
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    title: Option<String>,
    artist: Option<String>,
    artists: Option<Vec<NamedItem>>,
    album: Option<NamedItem>,
    video_id: Option<String>,
    thumbnails: Option<Vec<Thumbnail>>,
    #[serde(rename = "duration_seconds")]
    duration_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct Thumbnail {
    url: Option<String>,
    width: Option<u32>,
}

#[derive(Deserialize)]
struct NamedItem {
    name: Option<String>,
}

#[derive(Deserialize)]
struct SearchFailure {
    message: String,
}

impl SearchResult {
    fn into_track(self) -> Option<Track> {
        let id = self.video_id.filter(|id| valid_video_id(id))?;
        let title = self.title.filter(|title| !title.trim().is_empty())?;
        let artist = self
            .artist
            .or_else(|| self.artists?.into_iter().find_map(|artist| artist.name));
        let thumbnail_url = self
            .thumbnails
            .into_iter()
            .flatten()
            .filter_map(|thumbnail| {
                let url = Url::parse(thumbnail.url.as_deref()?).ok()?;
                if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some()
                {
                    return None;
                }
                Some((thumbnail.width.unwrap_or(96).abs_diff(96), url))
            })
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, url)| url.to_string());
        Some(Track {
            url: format!("https://music.youtube.com/watch?v={id}"),
            id,
            title,
            artist: artist.unwrap_or_default(),
            album: self.album.and_then(|album| album.name),
            thumbnail_url,
            duration_ms: self
                .duration_seconds
                .filter(|&seconds| seconds > 0)
                .and_then(|seconds| seconds.checked_mul(1000)),
        })
    }
}

pub fn valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

impl YoutubeMusic {
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let port = env::var("ECH_MUSIC_CATALOGUE_PORT")
            .as_deref()
            .unwrap_or("8732")
            .parse::<u16>()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(UPSTREAM_TIMEOUT)
            .build()?;
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        Ok(Self {
            client,
            address,
            search_url: format!("http://{address}/search"),
            state: Mutex::new(SearchState {
                next_request: Instant::now(),
                cache: VecDeque::new(),
            }),
        })
    }

    pub async fn is_ready(&self) -> bool {
        matches!(
            timeout(Duration::from_millis(500), TcpStream::connect(self.address)).await,
            Ok(Ok(_))
        )
    }

    pub async fn search(&self, query: &str) -> Result<Arc<TrackList>, ApiError> {
        let mut state = timeout(Duration::from_secs(5), self.state.lock())
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Retry the search in a few seconds.",
                )
            })?;
        let now = Instant::now();
        while state
            .cache
            .front()
            .is_some_and(|entry| entry.expires <= now)
        {
            state.cache.pop_front();
        }
        if let Some(entry) = state.cache.iter().find(|entry| entry.key == query) {
            return Ok(Arc::clone(&entry.results));
        }

        let results = Arc::new(self.query(&mut state, query).await?);
        if state.cache.len() == CACHE_LIMIT {
            state.cache.pop_front();
        }
        state.cache.push_back(CachedSearch {
            key: query.to_owned(),
            expires: Instant::now() + CACHE_TTL,
            results: Arc::clone(&results),
        });
        Ok(results)
    }

    async fn query(&self, state: &mut SearchState, query: &str) -> Result<TrackList, ApiError> {
        sleep_until(state.next_request).await;
        state.next_request = Instant::now() + REQUEST_INTERVAL;
        let response = self
            .client
            .post(&self.search_url)
            .json(&SearchRequest { query })
            .send()
            .await
            .map_err(catalogue_error)?;
        let status = response.status();
        if status == StatusCode::GATEWAY_TIMEOUT {
            return Err(catalogue_timeout());
        }
        if !status.is_success() {
            let failure = response
                .json::<SearchFailure>()
                .await
                .map_err(catalogue_error)?;
            eprintln!("ytmusicapi: {}", failure.message);
            return Err(ApiError::new(status, failure.message));
        }
        response
            .json::<Vec<SearchResult>>()
            .await
            .map(|results| TrackList {
                items: results
                    .into_iter()
                    .filter_map(SearchResult::into_track)
                    .collect(),
            })
            .map_err(catalogue_error)
    }
}

fn catalogue_timeout() -> ApiError {
    ApiError::new(
        StatusCode::GATEWAY_TIMEOUT,
        "YouTube Music did not respond in time.",
    )
}

fn catalogue_error(error: reqwest::Error) -> ApiError {
    if error.is_timeout() {
        catalogue_timeout()
    } else if error.is_connect() {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "The local ytmusicapi service is unavailable.",
        )
    } else {
        eprintln!("ytmusicapi: {error}");
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "Could not read the response from the local ytmusicapi service.",
        )
    }
}
