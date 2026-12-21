use axum::{
  Json, Router,
  extract::{DefaultBodyLimit, Path, State},
  routing::{get, post},
};
use log::warn;
use std::{
  net::SocketAddr,
  sync::{Arc, RwLock, mpsc::Sender},
};
use tower_http::trace::{self, TraceLayer};

use crate::{
  map::{ParameterUpdate, map_event::MapEvent},
  task_tracker::{TaskCategory, TaskGuard},
};

trait RepaintRequester: Send + Sync {
  fn request_repaint(&self);
}

struct EguiRepaintRequester {
  ctx: egui::Context,
}

struct ChannelRepaintRequester {
  sender: Sender<()>,
}

struct FnRepaintRequester {
  request: Box<dyn Fn() + Send + Sync>,
}

impl RepaintRequester for EguiRepaintRequester {
  fn request_repaint(&self) {
    self.ctx.request_repaint();
  }
}

impl RepaintRequester for ChannelRepaintRequester {
  fn request_repaint(&self) {
    let _ = self.sender.send(());
  }
}

impl RepaintRequester for FnRepaintRequester {
  fn request_repaint(&self) {
    (self.request)();
  }
}

#[derive(Clone)]
pub struct RepaintSignal {
  requester: Arc<dyn RepaintRequester>,
}

impl RepaintSignal {
  #[must_use]
  pub fn egui(ctx: egui::Context) -> Self {
    Self {
      requester: Arc::new(EguiRepaintRequester { ctx }),
    }
  }

  #[must_use]
  pub fn channel(sender: Sender<()>) -> Self {
    Self {
      requester: Arc::new(ChannelRepaintRequester { sender }),
    }
  }

  #[must_use]
  pub fn from_fn(request: impl Fn() + Send + Sync + 'static) -> Self {
    Self {
      requester: Arc::new(FnRepaintRequester {
        request: Box::new(request),
      }),
    }
  }

  pub fn request_repaint(&self) {
    self.requester.request_repaint();
  }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
pub struct MapState {
  pub clear_generation: u64,
  pub layers: Vec<LayerInfo>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct LayerInfo {
  pub id: String,
  pub visible: bool,
  pub shape_count: usize,
}

#[derive(serde::Serialize, Clone)]
pub struct ShapeInfo {
  pub index: usize,
  pub label: Option<String>,
  pub shape_type: &'static str,
  pub visible: bool,
}

pub const DEFAULT_PORT: u16 = 12345;

pub async fn mapvas_remote_handler(
  State(remote): State<Remote>,
  Json(event): Json<MapEvent>,
) -> String {
  remote.handle_map_event(event);
  42.to_string()
}

async fn get_state_handler(State(remote): State<Remote>) -> Json<MapState> {
  let state = remote
    .state
    .read()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .clone();
  Json(state)
}

async fn get_layer_shapes_handler(
  State(remote): State<Remote>,
  Path(id): Path<String>,
) -> Json<Vec<ShapeInfo>> {
  let shapes = remote
    .shape_info
    .read()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .get(&id)
    .cloned()
    .unwrap_or_default();
  Json(shapes)
}

async fn post_layer_handler(
  State(remote): State<Remote>,
  Json(body): Json<SetLayerVisible>,
) -> String {
  remote
    .layer_vis
    .send((body.id, body.visible))
    .inspect_err(|e| warn!("Failed to send layer_vis: {e}"))
    .ok();
  let repaint = remote.repaint.clone();
  std::thread::spawn(move || {
    std::thread::sleep(std::time::Duration::from_millis(1));
    repaint.request_repaint();
  });
  "ok".to_string()
}

async fn post_shape_handler(
  State(remote): State<Remote>,
  Path((layer_id, shape_idx)): Path<(String, usize)>,
  Json(body): Json<SetShapeVisible>,
) -> String {
  remote
    .shape_vis
    .send((layer_id, shape_idx, body.visible))
    .inspect_err(|e| warn!("Failed to send shape_vis: {e}"))
    .ok();
  let repaint = remote.repaint.clone();
  std::thread::spawn(move || {
    std::thread::sleep(std::time::Duration::from_millis(1));
    repaint.request_repaint();
  });
  "ok".to_string()
}

pub fn spawn_remote_runner(runtime: tokio::runtime::Runtime, remote: Remote) {
  std::thread::spawn(move || {
    log::info!("Mapcat server starting on dedicated runtime");
    runtime.block_on(async {
      remote_runner(remote).await;
    });
  });
}

pub fn spawn_remote_runner_on_handle(
  handle: impl std::borrow::Borrow<tokio::runtime::Handle>,
  remote: Remote,
) {
  let _server_task = handle.borrow().spawn(async move {
    log::info!("Mapcat server starting on shared runtime");
    remote_runner(remote).await;
  });
}

async fn healthcheck() {}

pub async fn remote_runner(remote: Remote) {
  let app = Router::new()
    .route("/", post(mapvas_remote_handler))
    .route("/healthcheck", get(healthcheck))
    .route("/state", get(get_state_handler))
    .route("/layer", post(post_layer_handler))
    .route("/layer/{id}/shapes", get(get_layer_shapes_handler))
    .route("/layer/{id}/shape/{idx}", post(post_shape_handler))
    .with_state(remote)
    .layer(DefaultBodyLimit::max(10_000_000_000_000))
    .layer(
      TraceLayer::new_for_http()
        .make_span_with(trace::DefaultMakeSpan::new().level(tracing::Level::INFO))
        .on_response(trace::DefaultOnResponse::new().level(tracing::Level::INFO)),
    );

  tokio::spawn(async {
    let _guard = TaskGuard::new("mapcat-server".to_string(), TaskCategory::Server);

    let addr = SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT));
    log::info!("Mapcat server binding to {addr}");
    let listener = tokio::net::TcpListener::bind(addr)
      .await
      .expect("Port is free.");
    log::info!("Mapcat server listening on port {DEFAULT_PORT}");
    let _ = axum::serve(listener, app).await;
  });

  // Keep it running.
  loop {
    tokio::time::sleep(tokio::time::Duration::from_hours(1)).await;
  }
}

#[derive(serde::Deserialize)]
struct SetLayerVisible {
  id: String,
  visible: bool,
}

#[derive(serde::Deserialize)]
struct SetShapeVisible {
  visible: bool,
}

#[derive(Clone)]
pub struct Remote {
  pub layer: Sender<MapEvent>,
  pub map_events: Sender<MapEvent>,
  pub command: Sender<ParameterUpdate>,
  pub layer_vis: Sender<(String, bool)>,
  pub shape_vis: Sender<(String, usize, bool)>,
  pub state: Arc<RwLock<MapState>>,
  pub shape_info: Arc<RwLock<std::collections::HashMap<String, Vec<ShapeInfo>>>>,
  pub repaint: RepaintSignal,
}

impl Remote {
  pub fn handle_map_event(&self, event: MapEvent) {
    match event {
      l @ MapEvent::Layer(_) => {
        self
          .layer
          .send(l)
          .inspect_err(|e| warn!("Failed to send layer event: {e}"))
          .ok();
      }
      MapEvent::Focus => {
        self
          .map_events
          .send(MapEvent::Focus)
          .inspect_err(|e| warn!("Failed to send focus event: {e}"))
          .ok();
      }
      f @ MapEvent::FocusOn { .. } => {
        self
          .map_events
          .send(f)
          .inspect_err(|e| warn!("Failed to send focus_on event: {e}"))
          .ok();
      }
      f @ MapEvent::FocusLayer { .. } => {
        self
          .map_events
          .send(f)
          .inspect_err(|e| warn!("Failed to send focus_layer event: {e}"))
          .ok();
      }
      f @ MapEvent::FocusShape { .. } => {
        self
          .map_events
          .send(f)
          .inspect_err(|e| warn!("Failed to send focus_shape event: {e}"))
          .ok();
      }
      MapEvent::Clear => {
        self
          .map_events
          .send(MapEvent::Clear)
          .inspect_err(|e| warn!("Failed to send clear event: {e}"))
          .ok();
      }
      e @ MapEvent::Shutdown => {
        self
          .map_events
          .send(e)
          .inspect_err(|e| warn!("Failed to send shutdown event: {e}"))
          .ok();
      }
      e @ MapEvent::Screenshot(_) => {
        // Send screenshot events through the main event channel for proper ordering
        self
          .map_events
          .send(e)
          .inspect_err(|e| warn!("Failed to send screenshot event: {e}"))
          .ok();
      }
    }
    // Delay repaint request to avoid deadlock during UI event processing
    let repaint = self.repaint.clone();
    std::thread::spawn(move || {
      std::thread::sleep(std::time::Duration::from_millis(1));
      repaint.request_repaint();
    });
  }

  /// Get a sender that properly routes all event types
  #[must_use]
  pub fn sender(&self) -> RoutingSender {
    RoutingSender {
      remote: self.clone(),
    }
  }
}

/// A sender that routes events through Remote's `handle_map_event`
pub struct RoutingSender {
  remote: Remote,
}

impl RoutingSender {
  /// Send a map event through the remote handler.
  ///
  /// # Errors
  ///
  /// This function currently never returns an error, but the signature is kept
  /// for future compatibility with potential channel send failures.
  pub fn send(&self, event: MapEvent) -> Result<(), std::sync::mpsc::SendError<MapEvent>> {
    self.remote.handle_map_event(event);
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::path::PathBuf;
  use std::sync::mpsc;

  struct TestRemote {
    remote: Remote,
    layer_rx: mpsc::Receiver<MapEvent>,
    map_events_rx: mpsc::Receiver<MapEvent>,
  }

  fn create_remote() -> TestRemote {
    let (layer_tx, layer_rx) = mpsc::channel();
    let (map_events_tx, map_events_rx) = mpsc::channel();
    let (command_tx, _command_rx) = mpsc::channel();
    let (layer_vis_tx, _layer_vis_rx) = mpsc::channel();
    let (shape_vis_tx, _shape_vis_rx) = mpsc::channel();
    let remote = Remote {
      layer: layer_tx,
      map_events: map_events_tx,
      command: command_tx,
      layer_vis: layer_vis_tx,
      shape_vis: shape_vis_tx,
      state: Arc::new(RwLock::new(MapState::default())),
      shape_info: Arc::new(RwLock::new(std::collections::HashMap::new())),
      repaint: RepaintSignal::egui(egui::Context::default()),
    };
    TestRemote {
      remote,
      layer_rx,
      map_events_rx,
    }
  }

  #[test]
  fn handle_layer_event() {
    let t = create_remote();
    let layer = crate::map::map_event::Layer::new("test".to_string());
    t.remote.handle_map_event(MapEvent::Layer(layer));
    let received = t
      .layer_rx
      .recv_timeout(std::time::Duration::from_secs(1))
      .unwrap();
    assert!(matches!(received, MapEvent::Layer(_)));
  }

  #[test]
  fn handle_focus_event() {
    let t = create_remote();
    t.remote.handle_map_event(MapEvent::Focus);
    let received = t
      .map_events_rx
      .recv_timeout(std::time::Duration::from_secs(1))
      .unwrap();
    assert!(matches!(received, MapEvent::Focus));
  }

  #[test]
  fn handle_focus_on_event() {
    let t = create_remote();
    let event = MapEvent::FocusOn {
      coordinate: crate::map::coordinates::WGS84Coordinate::new(52.5, 13.4),
      zoom_level: Some(10),
    };
    t.remote.handle_map_event(event);
    let received = t
      .map_events_rx
      .recv_timeout(std::time::Duration::from_secs(1))
      .unwrap();
    assert!(matches!(received, MapEvent::FocusOn { .. }));
  }

  #[test]
  fn handle_clear_event() {
    let t = create_remote();
    t.remote.handle_map_event(MapEvent::Clear);
    let received = t
      .map_events_rx
      .recv_timeout(std::time::Duration::from_secs(1))
      .unwrap();
    assert!(matches!(received, MapEvent::Clear));
  }

  #[test]
  fn handle_shutdown_event_goes_to_focus() {
    let t = create_remote();
    t.remote.handle_map_event(MapEvent::Shutdown);
    let received = t
      .map_events_rx
      .recv_timeout(std::time::Duration::from_secs(1))
      .unwrap();
    assert!(matches!(received, MapEvent::Shutdown));
  }

  #[test]
  fn handle_screenshot_event_goes_to_focus() {
    let t = create_remote();
    t.remote
      .handle_map_event(MapEvent::Screenshot(PathBuf::from("/tmp/test.png")));
    let received = t
      .map_events_rx
      .recv_timeout(std::time::Duration::from_secs(1))
      .unwrap();
    assert!(matches!(received, MapEvent::Screenshot(_)));
  }
}
