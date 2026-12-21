use std::path::PathBuf;

use crate::map::{
  coordinates::{PixelPosition, PixelRect, Transform},
  viewport::{MapViewport, fit_to_screen, zoom_with_center},
};
use bevy::{
  input::mouse::AccumulatedMouseScroll,
  prelude::*,
  window::{FileDragAndDrop, PrimaryWindow, Window},
};
use bevy_egui::{egui, input::EguiWantsInput};

const KEY_PAN_SPEED: f32 = 500.0;
const PAN_THRESHOLD: f32 = 3.0;
const DOUBLE_CLICK_MAX_INTERVAL_SECS: f64 = 0.35;
const DOUBLE_CLICK_MAX_DISTANCE: f32 = 8.0;

pub struct BevyMapPlugin;

impl Plugin for BevyMapPlugin {
  fn build(&self, app: &mut App) {
    app
      .init_resource::<BevyMapViewport>()
      .init_resource::<BevyMapControl>()
      .add_systems(Update, bevy_map_input);
  }
}

#[derive(Resource, Default)]
pub struct BevyMapViewport {
  viewport: Option<MapViewport>,
}

impl BevyMapViewport {
  pub fn set(&mut self, viewport: Option<MapViewport>) {
    self.viewport = viewport;
  }

  #[must_use]
  pub fn get(&self) -> Option<MapViewport> {
    self.viewport
  }
}

#[derive(Resource, Default)]
#[expect(
  clippy::struct_excessive_bools,
  reason = "Tracks independent mouse button and click states"
)]
pub struct BevyMapControl {
  dragging: bool,
  last_cursor_pos: Option<PixelPosition>,
  hover_pos: Option<PixelPosition>,
  pointer_blocking_rects: Vec<PixelRect>,
  last_left_click: Option<(PixelPosition, f64)>,
  left_drag_moved: bool,
  suppress_left_click_action: bool,
  secondary_drag_start: Option<PixelPosition>,
  secondary_drag_moved: bool,
  actions: Vec<BevyMapAction>,
}

pub struct BevyCommandDrag {
  pub pos: PixelPosition,
  pub delta: PixelPosition,
  pub transform: Transform,
}

pub enum BevyMapAction {
  CommandDrag(BevyCommandDrag),
  ContextMenu(PixelPosition),
  Click(PixelPosition),
  DoubleClick(PixelPosition),
  DroppedFile(PathBuf),
  Shortcut(BevyMapShortcut),
  TransformChanged(Transform),
}

#[derive(Clone, Copy)]
pub enum BevyMapShortcut {
  Clear,
  FocusAll,
  Paste,
  Copy,
  Screenshot,
}

impl BevyMapControl {
  pub fn ui(&self, ui: &mut egui::Ui, viewport: Option<MapViewport>) {
    ui.collapsing("Map Viewport", |ui| {
      if let Some(viewport) = viewport {
        stat_row(ui, "Zoom:", format!("{:.2}", viewport.transform.zoom));
        stat_row(
          ui,
          "Map rect:",
          format!("{:.0}x{:.0}", viewport.width(), viewport.height()),
        );
      } else {
        ui.label("No viewport yet");
      }
    });
  }

  #[must_use]
  pub fn hover_pos(&self) -> Option<PixelPosition> {
    self.hover_pos
  }

  pub fn take_actions(&mut self) -> Vec<BevyMapAction> {
    std::mem::take(&mut self.actions)
  }

  pub fn set_pointer_blocking_rects(&mut self, rects: Vec<PixelRect>) {
    self.pointer_blocking_rects = rects;
  }

  fn is_click_at(&self, cursor: PixelPosition) -> bool {
    self.dragging
      && !self.left_drag_moved
      && !self.suppress_left_click_action
      && self
        .last_cursor_pos
        .is_some_and(|start| pixel_distance(start, cursor) <= PAN_THRESHOLD)
  }

  fn pointer_blocked_at(&self, cursor: Option<PixelPosition>) -> bool {
    cursor.is_some_and(|cursor| {
      self
        .pointer_blocking_rects
        .iter()
        .any(|rect| rect.contains(cursor))
    })
  }
}

#[expect(
  clippy::needless_pass_by_value,
  clippy::too_many_arguments,
  reason = "Bevy injects system parameters by value"
)]
fn bevy_map_input(
  mut control: ResMut<BevyMapControl>,
  viewport: Res<BevyMapViewport>,
  windows: Query<&Window, With<PrimaryWindow>>,
  buttons: Res<ButtonInput<MouseButton>>,
  keys: Res<ButtonInput<KeyCode>>,
  scroll: Res<AccumulatedMouseScroll>,
  egui_wants_input: Res<EguiWantsInput>,
  time: Res<Time>,
  mut file_drops: MessageReader<FileDragAndDrop>,
) {
  for event in file_drops.read() {
    if let FileDragAndDrop::DroppedFile { path_buf, .. } = event {
      control
        .actions
        .push(BevyMapAction::DroppedFile(path_buf.clone()));
    }
  }

  let Some(viewport) = viewport.get() else {
    control.hover_pos = None;
    return;
  };
  let mut transform = viewport.transform;
  let Ok(window) = windows.single() else {
    return;
  };

  let cursor = cursor_pos(window);
  let cursor_in_viewport = cursor.is_some_and(|pos| viewport.contains(pos));
  let egui_popup_open = egui_wants_input.is_popup_open();
  let egui_pointer_blocked =
    egui_popup_open || egui_wants_input.is_using_pointer() || control.pointer_blocked_at(cursor);
  control.hover_pos = if !egui_pointer_blocked && cursor_in_viewport {
    cursor
  } else {
    None
  };
  let mut changed = false;

  if egui_pointer_blocked {
    control.dragging = false;
    control.last_cursor_pos = cursor;
    control.left_drag_moved = false;
    control.suppress_left_click_action = false;
    control.secondary_drag_start = None;
    control.secondary_drag_moved = false;
  } else {
    changed = handle_primary_button(
      &mut control,
      &buttons,
      cursor,
      cursor_in_viewport,
      time.elapsed_secs_f64(),
      &mut transform,
    );
    handle_secondary_button(
      &mut control,
      &buttons,
      cursor,
      cursor_in_viewport,
      transform,
    );
  }

  if !egui_pointer_blocked
    && cursor_in_viewport
    && scroll.delta.y != 0.0
    && let Some(cursor) = cursor
  {
    let zoom_delta = (scroll.delta.y + 1.0).clamp(0.8, 1.4).sqrt();
    if zoom_with_center(&mut transform, zoom_delta, cursor) {
      changed = true;
    }
  }

  if !egui_wants_input.wants_any_keyboard_input() {
    changed |= handle_map_keys(
      &mut control,
      &keys,
      time.delta_secs(),
      viewport,
      &mut transform,
    );
  }

  if changed {
    fit_to_screen(&mut transform, viewport.rect);
    control
      .actions
      .push(BevyMapAction::TransformChanged(transform));
  }
}

fn handle_primary_button(
  control: &mut BevyMapControl,
  buttons: &ButtonInput<MouseButton>,
  cursor: Option<PixelPosition>,
  cursor_in_viewport: bool,
  now: f64,
  transform: &mut Transform,
) -> bool {
  if buttons.just_pressed(MouseButton::Left) && cursor_in_viewport {
    if let Some(current) = cursor {
      if let Some((previous, previous_time)) = control.last_left_click {
        let interval = now - previous_time;
        let distance = pixel_distance(current, previous);
        if interval <= DOUBLE_CLICK_MAX_INTERVAL_SECS && distance <= DOUBLE_CLICK_MAX_DISTANCE {
          control.actions.push(BevyMapAction::DoubleClick(current));
          control.last_left_click = None;
          control.suppress_left_click_action = true;
        } else {
          control.last_left_click = Some((current, now));
          control.suppress_left_click_action = false;
        }
      } else {
        control.last_left_click = Some((current, now));
        control.suppress_left_click_action = false;
      }
    }
    control.dragging = true;
    control.left_drag_moved = false;
    control.last_cursor_pos = cursor;
  }
  if buttons.just_released(MouseButton::Left) {
    if cursor_in_viewport
      && let Some(cursor) = cursor
      && control.is_click_at(cursor)
    {
      control.actions.push(BevyMapAction::Click(cursor));
    }
    control.left_drag_moved = false;
    control.suppress_left_click_action = false;
  }
  if !buttons.pressed(MouseButton::Left) {
    control.dragging = false;
    control.last_cursor_pos = cursor;
  }
  if control.dragging
    && buttons.pressed(MouseButton::Left)
    && let (Some(last), Some(current)) = (control.last_cursor_pos, cursor)
  {
    let delta = pixel_delta(last, current);
    // Keep the press position until the cumulative motion starts a pan.
    if delta != PixelPosition::default()
      && (control.left_drag_moved || pixel_distance(last, current) > PAN_THRESHOLD)
    {
      control.left_drag_moved = true;
      control.last_left_click = None;
      transform.translate(delta);
      control.last_cursor_pos = Some(current);
      return true;
    }
  }

  false
}

fn handle_secondary_button(
  control: &mut BevyMapControl,
  buttons: &ButtonInput<MouseButton>,
  cursor: Option<PixelPosition>,
  cursor_in_viewport: bool,
  transform: Transform,
) {
  if buttons.just_pressed(MouseButton::Right) && cursor_in_viewport {
    control.secondary_drag_start = cursor;
    control.secondary_drag_moved = false;
  }
  if buttons.pressed(MouseButton::Right)
    && let (Some(start), Some(current)) = (control.secondary_drag_start, cursor)
  {
    let delta = pixel_delta(start, current);
    if delta != PixelPosition::default() {
      control.secondary_drag_moved = true;
      control
        .actions
        .push(BevyMapAction::CommandDrag(BevyCommandDrag {
          pos: current,
          delta,
          transform,
        }));
    }
  }
  if buttons.just_released(MouseButton::Right) {
    if let Some(start) = control.secondary_drag_start.take()
      && !control.secondary_drag_moved
      && cursor_in_viewport
    {
      control
        .actions
        .push(BevyMapAction::ContextMenu(cursor.unwrap_or(start)));
    }
    control.secondary_drag_moved = false;
  } else if !buttons.pressed(MouseButton::Right) {
    control.secondary_drag_start = None;
    control.secondary_drag_moved = false;
  }
}

fn handle_map_keys(
  control: &mut BevyMapControl,
  keys: &ButtonInput<KeyCode>,
  delta_secs: f32,
  viewport: MapViewport,
  transform: &mut Transform,
) -> bool {
  let mut changed = false;
  let mut pan = PixelPosition { x: 0.0, y: 0.0 };
  let pan_delta = KEY_PAN_SPEED * delta_secs;
  if keys.pressed(KeyCode::ArrowDown) {
    pan.y -= pan_delta;
  }
  if keys.pressed(KeyCode::ArrowLeft) {
    pan.x += pan_delta;
  }
  if keys.pressed(KeyCode::ArrowRight) {
    pan.x -= pan_delta;
  }
  if keys.pressed(KeyCode::ArrowUp) {
    pan.y += pan_delta;
  }
  if pan.x != 0.0 || pan.y != 0.0 {
    transform.translate(pan);
    changed = true;
  }
  if keys.just_pressed(KeyCode::Minus) && zoom_with_center(transform, 0.9, center(viewport)) {
    changed = true;
  }
  if (keys.just_pressed(KeyCode::Equal) || keys.just_pressed(KeyCode::NumpadEqual))
    && zoom_with_center(transform, 1.0 / 0.9, center(viewport))
  {
    changed = true;
  }
  for (key, shortcut) in [
    (KeyCode::Delete, BevyMapShortcut::Clear),
    (KeyCode::KeyF, BevyMapShortcut::FocusAll),
    (KeyCode::KeyV, BevyMapShortcut::Paste),
    (KeyCode::KeyC, BevyMapShortcut::Copy),
    (KeyCode::KeyS, BevyMapShortcut::Screenshot),
  ] {
    if keys.just_pressed(key) {
      control.actions.push(BevyMapAction::Shortcut(shortcut));
    }
  }
  changed
}

fn cursor_pos(window: &Window) -> Option<PixelPosition> {
  window
    .cursor_position()
    .map(|pos| PixelPosition { x: pos.x, y: pos.y })
}

fn pixel_delta(from: PixelPosition, to: PixelPosition) -> PixelPosition {
  PixelPosition {
    x: to.x - from.x,
    y: to.y - from.y,
  }
}

fn pixel_distance(a: PixelPosition, b: PixelPosition) -> f32 {
  let delta = pixel_delta(a, b);
  (delta.x * delta.x + delta.y * delta.y).sqrt()
}

fn center(viewport: MapViewport) -> PixelPosition {
  viewport.center()
}

fn stat_row(ui: &mut egui::Ui, label: &str, value: String) {
  ui.horizontal(|ui| {
    ui.label(label);
    ui.label(value);
  });
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn click_accepts_jitter_but_rejects_drags_and_unpaired_releases() {
    let mut control = BevyMapControl::default();
    let start = PixelPosition::default();
    control.last_cursor_pos = Some(start);
    assert!(!control.is_click_at(start));
    control.dragging = true;
    assert!(control.is_click_at(PixelPosition { x: 1.0, y: 1.0 }));
    assert!(!control.is_click_at(PixelPosition { x: 4.0, y: 0.0 }));
    control.left_drag_moved = true;
    assert!(!control.is_click_at(start));
  }
}
