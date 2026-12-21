use crate::config::{TileProvider, TileType};
use crate::map::coordinates::{Tile, TilePriority};
use log::{debug, error, trace, warn};
use regex::Regex;
use reqwest;
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt::Display;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
// Compile regex once at first use
static API_KEY_REGEX: LazyLock<Regex> =
  LazyLock::new(|| Regex::new("[Kk]ey=([A-Za-z0-9-_]*)").expect("API_KEY_REGEX pattern is valid"));
const DEFAULT_MAX_CONCURRENT_DOWNLOADS: usize = 6;
const OSM_MAX_CONCURRENT_DOWNLOADS: usize = 2;
const OSM_CACHE_NAMESPACE: &str = "osm-policy-v2";
use thiserror::Error;

#[derive(Error, Debug)]
pub enum TileLoaderError {
  #[error("Tile not available.")]
  TileNotAvailable { tile: Tile },
  #[error("Download already in progress.")]
  TileDownloadInProgress { tile: Tile },
  #[error("Regex compilation failed: {0}")]
  Regex(#[from] regex::Error),
  #[error("I/O error: {0}")]
  Io(#[from] std::io::Error),
}

/// The png data of a tile.
pub type TileData = Vec<u8>;

/// Determines if a tile should be downloaded or loaded from the cache.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub enum TileSource {
  All,
  Download,
  Cache,
}

impl Display for TileSource {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      TileSource::All => write!(f, "all"),
      TileSource::Download => write!(f, "download"),
      TileSource::Cache => write!(f, "cache"),
    }
  }
}

/// The interface the cached and non-cached tile loader.
#[allow(async_fn_in_trait)]
pub trait TileLoader {
  /// Tries to fetch the tile data asyncroneously.
  async fn tile_data(&self, tile: &Tile, source: TileSource) -> Result<TileData, TileLoaderError>;

  /// Tries to fetch the tile data with priority.
  async fn tile_data_with_priority(
    &self,
    tile: &Tile,
    source: TileSource,
    _priority: TilePriority,
  ) -> Result<TileData, TileLoaderError> {
    // Default implementation ignores priority
    self.tile_data(tile, source).await
  }
}

#[derive(Debug, Clone)]
struct TileCache {
  base_path: Option<PathBuf>,
  tile_type: TileType,
}

impl TileCache {
  fn path(&self, tile: &Tile) -> Option<PathBuf> {
    let ext = match self.tile_type {
      TileType::Raster => "png",
      TileType::Vector => "pbf",
    };
    self
      .base_path
      .clone()
      .map(|b| b.join(format!("{}_{}_{}.{}", tile.zoom, tile.x, tile.y, ext)))
  }

  fn cache_tile(&self, tile: &Tile, data: &[u8]) {
    if self.base_path.is_none() {
      return;
    }
    if let Some(path) = self.path(tile) {
      if let Err(e) = File::create(&path).and_then(|mut f| f.write_all(data)) {
        debug!("Error when writing file to {}: {}", path.display(), e);
      }
    } else {
      debug!("No valid path for caching tile: {tile:?}");
    }
  }
}

impl TileLoader for TileCache {
  async fn tile_data(
    &self,
    tile: &Tile,
    tile_source: TileSource,
  ) -> Result<TileData, TileLoaderError> {
    if tile_source == TileSource::Download {
      return Err(TileLoaderError::TileNotAvailable { tile: *tile });
    }
    match self.path(tile) {
      Some(p) => {
        if p.exists() {
          Ok(tokio::fs::read(p).await?)
        } else {
          Err(TileLoaderError::TileNotAvailable { tile: *tile })
        }
      }

      None => Err(TileLoaderError::TileNotAvailable { tile: *tile }),
    }
  }
}

#[derive(Debug)]
struct PendingDownload {
  tile: Tile,
  priority: TilePriority,
  ready: tokio::sync::oneshot::Sender<()>,
}

#[derive(Debug, Default)]
struct DownloadState {
  active: HashSet<Tile>,
  pending: Vec<PendingDownload>,
  failures: HashMap<Tile, Instant>,
}

#[derive(Debug)]
struct DownloadManager {
  state: Mutex<DownloadState>,
  max_concurrent: usize,
}

impl DownloadManager {
  fn new(max_concurrent: usize) -> Self {
    Self {
      state: Mutex::default(),
      max_concurrent,
    }
  }

  fn state(&self) -> std::sync::MutexGuard<'_, DownloadState> {
    self
      .state
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  async fn acquire(&self, tile: Tile, priority: TilePriority) -> Option<DownloadToken<'_>> {
    let wait = {
      let mut state = self.state();
      state
        .failures
        .retain(|_, time| time.elapsed() < Duration::from_secs(5));
      if state.active.contains(&tile) || state.failures.contains_key(&tile) {
        return None;
      }
      if let Some(request) = state
        .pending
        .iter_mut()
        .find(|request| request.tile == tile)
      {
        request.priority = request.priority.min(priority);
        return None;
      }
      if state.active.len() < self.max_concurrent {
        state.active.insert(tile);
        None
      } else {
        let (ready, wait) = tokio::sync::oneshot::channel();
        state.pending.push(PendingDownload {
          tile,
          priority,
          ready,
        });
        Some(wait)
      }
    };

    // Own the queue entry before awaiting so cancellation also releases a reserved slot.
    let token = DownloadToken {
      manager: self,
      tile,
      failed: false,
    };
    if let Some(wait) = wait {
      wait.await.ok()?;
    }
    Some(token)
  }
}

struct DownloadToken<'a> {
  manager: &'a DownloadManager,
  tile: Tile,
  failed: bool,
}

impl Drop for DownloadToken<'_> {
  fn drop(&mut self) {
    let mut state = self.manager.state();
    if !state.active.remove(&self.tile) {
      state.pending.retain(|request| request.tile != self.tile);
      return;
    }
    if self.failed {
      state.failures.insert(self.tile, Instant::now());
    }

    // Reserve the slot for the oldest waiter at the highest priority.
    if let Some((index, _)) = state
      .pending
      .iter()
      .enumerate()
      .min_by_key(|(_, request)| request.priority)
    {
      let next = state.pending.remove(index);
      state.active.insert(next.tile);
      drop(state);
      let _ = next.ready.send(());
    }
  }
}

fn is_osm_tile_provider_url(url_template: &str) -> bool {
  url_template.starts_with("https://tile.openstreetmap.org/")
    || url_template.starts_with("http://tile.openstreetmap.org/")
}

fn max_concurrent_downloads_for_url(url_template: &str) -> usize {
  if is_osm_tile_provider_url(url_template) {
    OSM_MAX_CONCURRENT_DOWNLOADS
  } else {
    DEFAULT_MAX_CONCURRENT_DOWNLOADS
  }
}

fn allows_preloading_for_url(url_template: &str) -> bool {
  !is_osm_tile_provider_url(url_template)
}

fn cache_key_for_url(url_template: &str) -> String {
  let sanitized_url = API_KEY_REGEX.replace(url_template, "*");
  if is_osm_tile_provider_url(url_template) {
    format!("{sanitized_url}:{OSM_CACHE_NAMESPACE}")
  } else {
    sanitized_url.into_owned()
  }
}

fn format_reqwest_error(error: &reqwest::Error) -> String {
  let mut message = error.to_string();
  let mut source = StdError::source(error);
  while let Some(error) = source {
    message.push_str(": ");
    message.push_str(&error.to_string());
    source = error.source();
  }
  message
}

#[derive(Debug)]
struct TileDownloader {
  name: String,
  url_template: String,
  download_manager: DownloadManager,
  client: reqwest::Client,
}

impl TileDownloader {
  pub fn name(&self) -> &str {
    &self.name
  }

  fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
      .user_agent(crate::APP_USER_AGENT)
      .timeout(Duration::from_secs(5))
      .build()
      .expect("client")
  }

  pub fn from_url(url: &str, name: String) -> Self {
    Self {
      name,
      url_template: url.to_string(),
      download_manager: DownloadManager::new(max_concurrent_downloads_for_url(url)),
      client: Self::build_client(),
    }
  }

  pub fn from_env() -> Self {
    let url_template = std::env::var("MAPVAS_TILE_URL").unwrap_or(String::from(
      "https://tile.openstreetmap.org/{zoom}/{x}/{y}.png",
    ));
    Self {
      name: "OSM".to_string(),
      download_manager: DownloadManager::new(max_concurrent_downloads_for_url(&url_template)),
      url_template,
      client: Self::build_client(),
    }
  }

  fn requires_osm_attribution(&self) -> bool {
    is_osm_tile_provider_url(&self.url_template)
  }

  fn allows_preloading(&self) -> bool {
    allows_preloading_for_url(&self.url_template)
  }

  fn get_path_for_tile(&self, tile: &Tile) -> String {
    self
      .url_template
      .replace("{x}", &tile.x.to_string())
      .replace("{y}", &tile.y.to_string())
      .replace("{zoom}", &tile.zoom.to_string())
  }
}

impl TileLoader for TileDownloader {
  async fn tile_data(
    &self,
    tile: &Tile,
    tile_source: TileSource,
  ) -> Result<TileData, TileLoaderError> {
    self
      .tile_data_with_priority(tile, tile_source, TilePriority::Current)
      .await
  }

  async fn tile_data_with_priority(
    &self,
    tile: &Tile,
    tile_source: TileSource,
    priority: TilePriority,
  ) -> Result<TileData, TileLoaderError> {
    if tile_source == TileSource::Cache {
      return Err(TileLoaderError::TileNotAvailable { tile: *tile });
    }

    let Some(mut token) = self.download_manager.acquire(*tile, priority).await else {
      return Err(TileLoaderError::TileDownloadInProgress { tile: *tile });
    };
    let result = self.fetch_tile(tile).await;
    token.failed = result.is_err();
    result
  }
}

impl TileDownloader {
  async fn fetch_tile(&self, tile: &Tile) -> Result<TileData, TileLoaderError> {
    let url = self.get_path_for_tile(tile);
    let response = {
      let mut attempt = 1;
      loop {
        match self.client.get(&url).send().await {
          Ok(response) => break response,
          Err(error) if attempt == 1 => {
            warn!(
              "Retrying tile {tile:?} from {url} with provider {} after request error: {}",
              self.name,
              format_reqwest_error(&error)
            );
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(100)).await;
          }
          Err(error) => {
            let formatted_error = format_reqwest_error(&error);
            error!(
              "Error when downloading tile {tile:?} from {url} with provider {} after {attempt} attempts: {formatted_error}",
              self.name
            );
            return Err(TileLoaderError::TileNotAvailable { tile: *tile });
          }
        }
      }
    };

    let result = if response.status() == reqwest::StatusCode::OK {
      let data = match response.bytes().await {
        Ok(data) => data,
        Err(error) => {
          let formatted_error = format_reqwest_error(&error);
          error!(
            "Error when reading tile response {tile:?} from {url} with provider {}: {formatted_error}",
            self.name
          );
          return Err(TileLoaderError::TileNotAvailable { tile: *tile });
        }
      };
      if data.is_empty() {
        error!(
          "Tile {tile:?} from {url} with provider {} has empty response",
          self.name
        );
        Err(TileLoaderError::TileNotAvailable { tile: *tile })
      } else {
        Ok(data.to_vec())
      }
    } else {
      error!(
        "Error when downloading tile {tile:?} from {url} with provider {}: HTTP {}",
        self.name,
        response.status()
      );
      Err(TileLoaderError::TileNotAvailable { tile: *tile })
    };
    debug!("Downloaded {tile:?}.");

    result
  }
}

#[derive(Debug)]
pub struct CachedTileLoader {
  cache: TileCache,
  loader: TileDownloader,
  format: TileType,
  max_zoom: u8,
}

impl CachedTileLoader {
  #[must_use]
  pub fn name(&self) -> &str {
    self.loader.name()
  }

  #[must_use]
  pub fn tile_type(&self) -> TileType {
    self.format
  }

  #[must_use]
  pub fn max_zoom(&self) -> u8 {
    self.max_zoom
  }

  #[must_use]
  pub fn requires_osm_attribution(&self) -> bool {
    self.loader.requires_osm_attribution()
  }

  #[must_use]
  pub fn allows_preloading(&self) -> bool {
    self.loader.allows_preloading()
  }

  #[must_use]
  pub fn tiles_downloading(&self) -> usize {
    self.loader.download_manager.state().active.len()
  }

  #[must_use]
  pub fn tiles_queued(&self) -> usize {
    self.loader.download_manager.state().pending.len()
  }

  pub fn from_config(config: &crate::config::Config) -> impl Iterator<Item = Self> {
    config
      .tile_provider
      .iter()
      .map(|url| CachedTileLoader::from_url(url, config.tile_cache_dir.clone()))
  }

  fn from_url(provider: &TileProvider, cache: Option<PathBuf>) -> Self {
    let tile_loader = TileDownloader::from_url(&provider.url, provider.name.clone());
    let cache_path = cache.map(|mut p| {
      let res = cache_key_for_url(&tile_loader.url_template);
      let mut hasher = DefaultHasher::new();
      res.hash(&mut hasher);
      p.push(hasher.finish().to_string());
      p
    });

    Self::create_cache(cache_path.as_ref());

    let tile_type = provider.tile_type;
    let tile_cache = TileCache {
      base_path: cache_path,
      tile_type,
    };
    CachedTileLoader {
      cache: tile_cache,
      loader: tile_loader,
      format: tile_type,
      max_zoom: provider.get_max_zoom(),
    }
  }

  /// Reads tile data from the local cache without triggering a network download.
  ///
  /// # Errors
  ///
  /// Returns [`TileLoaderError::TileNotAvailable`] if the tile is not present in
  /// the cache, or an I/O error if reading the cached file fails.
  pub async fn get_from_cache(
    &self,
    tile: &Tile,
    tile_source: TileSource,
  ) -> Result<TileData, TileLoaderError> {
    self.cache.tile_data(tile, tile_source).await
  }

  fn create_cache(cache_path: Option<&PathBuf>) {
    let Some(cache_path) = cache_path else { return };
    if cache_path.exists() {
      return;
    }
    let _ = fs::create_dir_all(cache_path).inspect_err(|e| {
      error!("Failed to create cache directory: {e}");
    });
  }

  async fn download_with_priority(
    &self,
    tile: &Tile,
    tile_source: TileSource,
    priority: TilePriority,
  ) -> Result<TileData, TileLoaderError> {
    match self
      .loader
      .tile_data_with_priority(tile, tile_source, priority)
      .await
    {
      Ok(data) => {
        self.cache.cache_tile(tile, &data);
        match data.len() {
          0..=100 => Err(TileLoaderError::TileNotAvailable { tile: *tile }),
          _ => Ok(data),
        }
      }
      Err(e) => Err(e),
    }
  }
}

impl Default for CachedTileLoader {
  fn default() -> CachedTileLoader {
    let base_path = match std::env::var("TILECACHE") {
      Ok(path) => Some(PathBuf::from(path)),
      Err(_) => None,
    };

    let tile_loader = TileDownloader::from_env();
    let cache_path = base_path.map(|mut p| {
      let res = cache_key_for_url(&tile_loader.url_template);
      let mut hasher = DefaultHasher::new();
      res.hash(&mut hasher);
      p.push(hasher.finish().to_string());
      p
    });

    Self::create_cache(cache_path.as_ref());
    let tile_cache = TileCache {
      base_path: cache_path,
      tile_type: TileType::Raster,
    };

    CachedTileLoader {
      cache: tile_cache,
      loader: tile_loader,
      format: TileType::Raster,
      max_zoom: 19, // Default for raster tiles
    }
  }
}

impl TileLoader for CachedTileLoader {
  async fn tile_data(
    &self,
    tile: &Tile,
    tile_source: TileSource,
  ) -> Result<TileData, TileLoaderError> {
    self
      .tile_data_with_priority(tile, tile_source, TilePriority::Current)
      .await
  }

  async fn tile_data_with_priority(
    &self,
    tile: &Tile,
    tile_source: TileSource,
    priority: TilePriority,
  ) -> Result<TileData, TileLoaderError> {
    trace!("Loading tile from file {:?}", &tile);
    if let Ok(data) = self.get_from_cache(tile, tile_source).await {
      debug!("cache_hit: {tile:?}");
      Ok(data)
    } else {
      debug!("cache_miss: {tile:?}");
      self
        .download_with_priority(tile, tile_source, priority)
        .await
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn busy_downloads_wait_once_and_resume_in_priority_order() {
    let manager = DownloadManager::new(1);
    let tile = |x| Tile { x, y: 0, zoom: 2 };
    let first = manager
      .acquire(tile(0), TilePriority::Current)
      .await
      .unwrap();
    let mut preload = Box::pin(manager.acquire(tile(1), TilePriority::Adjacent));
    let mut visible = Box::pin(manager.acquire(tile(2), TilePriority::Current));
    assert!(futures::poll!(&mut preload).is_pending());
    assert!(futures::poll!(&mut visible).is_pending());
    for _ in 0..10_000 {
      assert!(
        manager
          .acquire(tile(2), TilePriority::Current)
          .await
          .is_none()
      );
    }
    assert_eq!(manager.state().pending.len(), 2);
    drop(first);
    assert!(futures::poll!(&mut preload).is_pending());
    let current = futures::poll!(&mut visible).map(|token| token.unwrap());
    assert!(current.is_ready());
    assert!(manager.state().active.contains(&tile(2)));
    drop(current);
    assert!(manager.state().active.contains(&tile(1)));
    drop(preload);
    assert!(manager.state().active.is_empty());
    assert!(manager.state().pending.is_empty());
  }

  #[tokio::test]
  async fn cancelled_waiters_leave_the_queue_and_only_failures_back_off() {
    let manager = DownloadManager::new(1);
    let tile = Tile {
      x: 0,
      y: 0,
      zoom: 1,
    };
    let first = manager.acquire(tile, TilePriority::Current).await.unwrap();
    let mut waiting = Box::pin(manager.acquire(Tile { x: 1, ..tile }, TilePriority::Adjacent));
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(waiting);
    assert!(manager.state().pending.is_empty());
    drop(first);
    let mut retry = manager.acquire(tile, TilePriority::Current).await.unwrap();
    retry.failed = true;
    drop(retry);
    assert!(manager.acquire(tile, TilePriority::Current).await.is_none());
    assert!(manager.state().active.is_empty());
  }

  #[test]
  fn app_user_agent_identifies_mapvas() {
    assert!(crate::APP_USER_AGENT.starts_with("MapVas/"));
    assert!(crate::APP_USER_AGENT.contains(env!("CARGO_PKG_HOMEPAGE")));
  }

  #[test]
  fn detects_osm_tile_provider_urls() {
    assert!(is_osm_tile_provider_url(
      "https://tile.openstreetmap.org/{zoom}/{x}/{y}.png"
    ));
    assert!(is_osm_tile_provider_url(
      "http://tile.openstreetmap.org/{zoom}/{x}/{y}.png"
    ));
    assert!(!is_osm_tile_provider_url(
      "https://tiles.example.com/{zoom}/{x}/{y}.png"
    ));
  }

  #[test]
  fn throttles_only_osm_tile_provider() {
    let osm = "https://tile.openstreetmap.org/{zoom}/{x}/{y}.png";
    let custom = "https://tiles.example.com/{zoom}/{x}/{y}.png";
    let local = "http://192.168.0.44:3000/20260109/{zoom}/{x}/{y}";

    assert_eq!(
      max_concurrent_downloads_for_url(osm),
      OSM_MAX_CONCURRENT_DOWNLOADS
    );
    assert_eq!(
      max_concurrent_downloads_for_url(custom),
      DEFAULT_MAX_CONCURRENT_DOWNLOADS
    );
    assert_eq!(
      max_concurrent_downloads_for_url(local),
      DEFAULT_MAX_CONCURRENT_DOWNLOADS
    );

    assert!(!allows_preloading_for_url(osm));
    assert!(allows_preloading_for_url(custom));
    assert!(allows_preloading_for_url(local));
  }

  #[test]
  fn namespaces_osm_cache_key() {
    let osm_key = cache_key_for_url("https://tile.openstreetmap.org/{zoom}/{x}/{y}.png");
    let custom_key = cache_key_for_url("https://tiles.example.com/{zoom}/{x}/{y}.png");

    assert!(osm_key.ends_with(OSM_CACHE_NAMESPACE));
    assert!(!custom_key.ends_with(OSM_CACHE_NAMESPACE));
  }
}
