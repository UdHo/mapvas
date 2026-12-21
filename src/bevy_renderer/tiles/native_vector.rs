mod content;

use content::native_vector_color;
pub(super) use content::native_vector_tile_content;

use crate::map::{
  coordinates::{CANVAS_SIZE, PixelCoordinate, PixelPosition, Tile, TileCoordinate},
  tile_renderer::{StyleConfig, should_show_place_point_label, style_config},
  viewport::MapViewport,
};
use bevy::{prelude::*, sprite::Anchor};
use rstar::{AABB, RTree, primitives::Rectangle as LabelRect};

use super::super::{map::BevyMapViewport, surface::BevyRenderSurface};
use super::{
  BevyNativeVectorTileLabelMarker, BevyNativeVectorTileLabelText, BevyNativeVectorTileMesh,
  BevyTileLayer, BevyTileOverlayGizmos, LabelLayout, NativeVectorDebugFeature,
  NativeVectorDebugGeometry, NativeVectorDebugSelection, NativeVectorTileBounds,
  NativeVectorTileLabelCopy, NativeVectorTileLabelInstance, NativeVectorTileMeshInstance,
  fonts::BevyTileLabelFonts,
  screen::{
    native_vector_bounds_visible_wrap_offsets, native_vector_label_font_size,
    native_vector_label_screen_positions, native_vector_tile_transform, screen_to_bevy_2d,
  },
};

const NATIVE_VECTOR_LABEL_MARKER_Z: f32 = -24.0;
const NATIVE_VECTOR_LABEL_TEXT_Z: f32 = -23.0;
const DEBUG_POINT_HIT_SCREEN_RADIUS: f32 = 8.0;
const DEBUG_LINE_HIT_SCREEN_RADIUS: f32 = 6.0;
const DEBUG_SELECTION_COLOR: Color = Color::srgb(1.0, 0.72, 0.0);

type NativeVectorLabelMarkerQuery<'w, 's> = Query<
  'w,
  's,
  (
    Entity,
    &'static mut Transform,
    &'static mut Sprite,
    &'static mut Visibility,
  ),
  (
    With<BevyNativeVectorTileLabelMarker>,
    Without<BevyNativeVectorTileLabelText>,
  ),
>;

type NativeVectorLabelTextQuery<'w, 's> = Query<
  'w,
  's,
  (
    Entity,
    &'static mut Transform,
    &'static mut Text2d,
    &'static mut TextFont,
    &'static mut TextColor,
    &'static mut Anchor,
    &'static mut Visibility,
  ),
  (
    With<BevyNativeVectorTileLabelText>,
    Without<BevyNativeVectorTileLabelMarker>,
  ),
>;

pub(super) fn select_debug_feature(
  layer: &BevyTileLayer,
  viewport: MapViewport,
  screen_pos: PixelPosition,
) -> Option<NativeVectorDebugSelection> {
  let click = viewport.transform.invert().apply(screen_pos);
  let click = PixelCoordinate {
    x: click.x.rem_euclid(CANVAS_SIZE),
    y: click.y,
  };
  let point_tolerance = DEBUG_POINT_HIT_SCREEN_RADIUS / viewport.transform.zoom.max(0.001);
  let line_tolerance = DEBUG_LINE_HIT_SCREEN_RADIUS / viewport.transform.zoom.max(0.001);
  let mut best = None::<((u8, f32), &NativeVectorDebugFeature)>;

  // A fallback parent may still be drawn for a sibling of the clicked tile.
  let drawn = &layer.plan.drawn;
  let click_zoom = drawn
    .iter()
    .filter(|tile| native_vector_request_tile_at(click, tile.zoom) == **tile)
    .map(|tile| tile.zoom)
    .max()?;

  for tile in drawn {
    if tile.zoom < click_zoom {
      continue;
    }
    let Some(entry) = layer.loaded_native_vector_tiles.get(tile) else {
      continue;
    };
    for feature in &entry.debug_features {
      let Some(score) = debug_feature_hit_score(feature, click, point_tolerance, line_tolerance)
      else {
        continue;
      };
      if best
        .as_ref()
        .is_none_or(|(best_score, _)| score < *best_score)
      {
        best = Some((score, feature));
      }
    }
  }

  best.map(|(_, feature)| NativeVectorDebugSelection {
    click,
    feature: feature.clone(),
  })
}

#[expect(
  clippy::needless_pass_by_value,
  reason = "Bevy injects system parameters by value"
)]
pub(super) fn draw_native_vector_debug_selection(
  layer: Res<BevyTileLayer>,
  viewport: Res<BevyMapViewport>,
  surface: Res<BevyRenderSurface>,
  mut gizmos: Gizmos<BevyTileOverlayGizmos>,
) {
  if !layer.debug_elements_enabled {
    return;
  }
  let Some(selection) = &layer.selected_debug_feature else {
    return;
  };
  let Some(viewport) = viewport.get() else {
    return;
  };
  let surface = *surface;
  draw_debug_feature_geometry(&selection.feature, viewport, surface, &mut gizmos);
  draw_debug_feature_bounds(selection.feature.bounds, viewport, surface, &mut gizmos);
}

fn debug_feature_hit_score(
  feature: &NativeVectorDebugFeature,
  click: PixelCoordinate,
  point_tolerance: f32,
  line_tolerance: f32,
) -> Option<(u8, f32)> {
  let bounds_tolerance = point_tolerance.max(line_tolerance);
  if !debug_bounds_contains(feature.bounds, click, bounds_tolerance) {
    return None;
  }

  match &feature.geometry {
    NativeVectorDebugGeometry::Points(points) => points
      .iter()
      .map(|point| point.sq_dist(&click))
      .filter(|distance| *distance <= point_tolerance * point_tolerance)
      .min_by(f32::total_cmp)
      .map(|distance| (0, distance)),
    NativeVectorDebugGeometry::Lines(lines) => lines
      .iter()
      .flat_map(|line| line.windows(2))
      .map(|segment| click.sq_distance_line_segment(&segment[0], &segment[1]))
      .filter(|distance| *distance <= line_tolerance * line_tolerance)
      .min_by(f32::total_cmp)
      .map(|distance| (1, distance)),
    NativeVectorDebugGeometry::Polygons(rings) => rings
      .iter()
      .fold(false, |inside, ring| inside ^ point_in_ring(click, ring))
      .then(|| (2, debug_bounds_area(feature.bounds))),
  }
}

fn debug_bounds_contains(
  bounds: NativeVectorTileBounds,
  point: PixelCoordinate,
  padding: f32,
) -> bool {
  bounds.min_x - padding <= point.x
    && point.x <= bounds.max_x + padding
    && bounds.min_y - padding <= point.y
    && point.y <= bounds.max_y + padding
}

fn debug_bounds_area(bounds: NativeVectorTileBounds) -> f32 {
  (bounds.max_x - bounds.min_x).abs() * (bounds.max_y - bounds.min_y).abs()
}

fn point_in_ring(point: PixelCoordinate, ring: &[PixelCoordinate]) -> bool {
  if ring.len() < 3 {
    return false;
  }

  let mut inside = false;
  let mut previous = ring[ring.len() - 1];
  for current in ring {
    if (current.y > point.y) != (previous.y > point.y) {
      let x_intersection =
        (previous.x - current.x) * (point.y - current.y) / (previous.y - current.y) + current.x;
      if point.x < x_intersection {
        inside = !inside;
      }
    }
    previous = *current;
  }
  inside
}

fn draw_debug_feature_geometry(
  feature: &NativeVectorDebugFeature,
  viewport: MapViewport,
  surface: BevyRenderSurface,
  gizmos: &mut Gizmos<BevyTileOverlayGizmos>,
) {
  let wrap_offsets = native_vector_bounds_visible_wrap_offsets(feature.bounds, viewport);
  match &feature.geometry {
    NativeVectorDebugGeometry::Points(points) => {
      for point in points {
        for wrap_offset in &wrap_offsets {
          draw_debug_point(
            shifted_debug_point(*point, *wrap_offset),
            viewport,
            surface,
            gizmos,
          );
        }
      }
    }
    NativeVectorDebugGeometry::Lines(lines) | NativeVectorDebugGeometry::Polygons(lines) => {
      for line in lines {
        for wrap_offset in &wrap_offsets {
          draw_debug_path(line, *wrap_offset, viewport, surface, gizmos);
        }
      }
    }
  }
}

fn draw_debug_feature_bounds(
  bounds: NativeVectorTileBounds,
  viewport: MapViewport,
  surface: BevyRenderSurface,
  gizmos: &mut Gizmos<BevyTileOverlayGizmos>,
) {
  for wrap_offset in native_vector_bounds_visible_wrap_offsets(bounds, viewport) {
    let top_left = PixelCoordinate {
      x: bounds.min_x + wrap_offset,
      y: bounds.min_y,
    };
    let top_right = PixelCoordinate {
      x: bounds.max_x + wrap_offset,
      y: bounds.min_y,
    };
    let bottom_right = PixelCoordinate {
      x: bounds.max_x + wrap_offset,
      y: bounds.max_y,
    };
    let bottom_left = PixelCoordinate {
      x: bounds.min_x + wrap_offset,
      y: bounds.max_y,
    };
    draw_debug_world_line(top_left, top_right, viewport, surface, gizmos);
    draw_debug_world_line(top_right, bottom_right, viewport, surface, gizmos);
    draw_debug_world_line(bottom_right, bottom_left, viewport, surface, gizmos);
    draw_debug_world_line(bottom_left, top_left, viewport, surface, gizmos);
  }
}

fn draw_debug_path(
  path: &[PixelCoordinate],
  wrap_offset: f32,
  viewport: MapViewport,
  surface: BevyRenderSurface,
  gizmos: &mut Gizmos<BevyTileOverlayGizmos>,
) {
  for segment in path.windows(2) {
    draw_debug_world_line(
      shifted_debug_point(segment[0], wrap_offset),
      shifted_debug_point(segment[1], wrap_offset),
      viewport,
      surface,
      gizmos,
    );
  }
}

fn draw_debug_point(
  point: PixelCoordinate,
  viewport: MapViewport,
  surface: BevyRenderSurface,
  gizmos: &mut Gizmos<BevyTileOverlayGizmos>,
) {
  let screen = viewport.transform.apply(point);
  if !viewport.rect.contains(screen) {
    return;
  }
  let center = screen_to_bevy_2d(screen, surface);
  let radius = DEBUG_POINT_HIT_SCREEN_RADIUS;
  gizmos.line_2d(
    Vec2::new(center.x - radius, center.y),
    Vec2::new(center.x + radius, center.y),
    DEBUG_SELECTION_COLOR,
  );
  gizmos.line_2d(
    Vec2::new(center.x, center.y - radius),
    Vec2::new(center.x, center.y + radius),
    DEBUG_SELECTION_COLOR,
  );
}

fn draw_debug_world_line(
  from: PixelCoordinate,
  to: PixelCoordinate,
  viewport: MapViewport,
  surface: BevyRenderSurface,
  gizmos: &mut Gizmos<BevyTileOverlayGizmos>,
) {
  let from_screen = viewport.transform.apply(from);
  let to_screen = viewport.transform.apply(to);
  // Both endpoints can be outside the viewport on a visible segment.
  gizmos.line_2d(
    screen_to_bevy_2d(from_screen, surface),
    screen_to_bevy_2d(to_screen, surface),
    DEBUG_SELECTION_COLOR,
  );
}

fn shifted_debug_point(point: PixelCoordinate, wrap_offset: f32) -> PixelCoordinate {
  PixelCoordinate {
    x: point.x + wrap_offset,
    y: point.y,
  }
}

#[expect(
  clippy::needless_pass_by_value,
  reason = "Bevy injects system parameters by value"
)]
pub(super) fn update_native_vector_tiles(
  mut commands: Commands,
  mut layer: ResMut<BevyTileLayer>,
  viewport: Res<BevyMapViewport>,
  surface: Res<BevyRenderSurface>,
  mut meshes: Query<(Entity, &mut Transform, &mut Visibility), With<BevyNativeVectorTileMesh>>,
) {
  let layer = &mut *layer;
  for tile in &layer.plan.retired {
    if let Some(entry) = layer.loaded_native_vector_tiles.get(tile) {
      for instance in &entry.instances {
        hide_native_vector_tile_entities(&instance.entities, &mut meshes);
      }
    }
  }
  let Some(viewport) = viewport
    .get()
    .filter(|_| layer.native_vector_tiles_active())
  else {
    return;
  };
  let surface = *surface;
  for tile in &layer.plan.ordered {
    let entry = layer
      .loaded_native_vector_tiles
      .get_mut(tile)
      .expect("planned vector tile");
    for instance in &mut entry.instances {
      update_native_vector_tile_mesh_instance(
        &mut commands,
        viewport,
        surface,
        instance,
        &mut meshes,
      );
    }
  }
}

#[expect(
  clippy::needless_pass_by_value,
  reason = "Bevy injects system parameters by value"
)]
pub(super) fn update_native_vector_tile_labels(
  mut commands: Commands,
  mut layer: ResMut<BevyTileLayer>,
  label_fonts: Res<BevyTileLabelFonts>,
  viewport: Res<BevyMapViewport>,
  surface: Res<BevyRenderSurface>,
  mut markers: NativeVectorLabelMarkerQuery<'_, '_>,
  mut texts: NativeVectorLabelTextQuery<'_, '_>,
) {
  let layer = &mut *layer;
  for tile in &layer.plan.retired {
    if let Some(entry) = layer.loaded_native_vector_tiles.get(tile) {
      for label in &entry.labels {
        hide_native_vector_tile_label_entities(&label.entities, &mut markers, &mut texts);
      }
    }
  }
  let Some(viewport) = viewport
    .get()
    .filter(|_| layer.native_vector_tiles_active())
  else {
    return;
  };
  let surface = *surface;
  let cfg = style_config();
  let request_zoom = layer.current_request_zoom;
  let map_zoom = layer.current_ideal_zoom;
  let mut candidates = Vec::new();
  for tile in &layer.plan.ordered {
    let entry = layer
      .loaded_native_vector_tiles
      .get_mut(tile)
      .expect("planned vector tile");
    for (index, label) in entry.labels.iter_mut().enumerate() {
      // Tile detail, overzoom and parent fallback can all differ from the live zoom.
      if !label.layout.fits(
        map_zoom,
        viewport.transform.zoom,
        label.base_font_size,
        &cfg,
      ) || !should_show_place_point_label(label.max_point_zoom, map_zoom)
      {
        hide_native_vector_tile_label_entities(&label.entities, &mut markers, &mut texts);
        continue;
      }
      if layer
        .plan
        .owners
        .get(&native_vector_request_tile_at(label.coord, request_zoom))
        != Some(tile)
      {
        hide_native_vector_tile_label_entities(&label.entities, &mut markers, &mut texts);
        continue;
      }
      let positions = native_vector_label_screen_positions(label.coord, viewport);
      if positions.is_empty() {
        hide_native_vector_tile_label_entities(&label.entities, &mut markers, &mut texts);
        continue;
      }
      candidates.push((
        label.base_font_size,
        label.layout.min_zoom,
        *tile,
        index,
        positions,
      ));
    }
  }

  // Resolve conflicts across tile edges. Keep tile order for equally important labels.
  candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
  let mut frame = LabelFrame {
    surface,
    cfg: &cfg,
    font: &label_fonts.map_label,
    occupied: RTree::new(),
  };
  for (_, _, tile, index, positions) in candidates {
    let label = &mut layer
      .loaded_native_vector_tiles
      .get_mut(&tile)
      .expect("planned vector tile")
      .labels[index];
    update_native_vector_tile_label_instance(
      &mut commands,
      positions,
      &mut frame,
      label,
      &mut markers,
      &mut texts,
    );
  }
}

impl LabelLayout {
  #[allow(clippy::cast_precision_loss)]
  fn width(&self, font_size: f32, cfg: &StyleConfig) -> f32 {
    self.char_count as f32 * cfg.font_sizes.char_width_ratio * font_size
  }

  fn fits(&self, map_zoom: u8, scale: f32, base_font_size: f32, cfg: &StyleConfig) -> bool {
    map_zoom >= self.min_zoom
      && self.path_length.is_none_or(|length| {
        let font_size = native_vector_label_font_size(base_font_size, cfg);
        self.width(font_size, cfg) <= length * scale * cfg.font_sizes.max_path_coverage
      })
  }
}

fn reserve_label(
  occupied: &mut RTree<LabelRect<[f32; 2]>>,
  position: PixelPosition,
  width: f32,
  height: f32,
  centered: bool,
  offset: f32,
  radius: f32,
) -> bool {
  let left = if centered {
    position.x - width * 0.5
  } else {
    position.x + offset
  };
  let min_x = if centered { left } else { position.x - radius };
  let half_height = height * 0.6;
  let bounds = AABB::from_corners(
    [min_x - 2.0, position.y - half_height - 1.0],
    [left + width + 2.0, position.y + half_height + 1.0],
  );
  if occupied
    .locate_in_envelope_intersecting(bounds)
    .next()
    .is_some()
  {
    return false;
  }
  occupied.insert(LabelRect::from_aabb(bounds));
  true
}

fn native_vector_request_tile_at(coord: PixelCoordinate, zoom: u8) -> Tile {
  Tile::from(TileCoordinate::from_pixel_position(
    PixelCoordinate {
      x: coord.x.rem_euclid(CANVAS_SIZE),
      y: coord.y,
    },
    zoom,
  ))
}

fn update_native_vector_tile_mesh_instance(
  commands: &mut Commands,
  viewport: MapViewport,
  surface: BevyRenderSurface,
  instance: &mut NativeVectorTileMeshInstance,
  meshes: &mut Query<(Entity, &mut Transform, &mut Visibility), With<BevyNativeVectorTileMesh>>,
) {
  let wrap_offsets = native_vector_bounds_visible_wrap_offsets(instance.bounds, viewport);
  for (entity_index, wrap_offset) in wrap_offsets.iter().copied().enumerate() {
    let transform =
      native_vector_tile_transform(viewport, surface, instance.origin, wrap_offset, instance.z);
    if let Some(entity) = instance.entities.get(entity_index).copied() {
      if let Ok((_, mut mesh_transform, mut visibility)) = meshes.get_mut(entity) {
        mesh_transform.set_if_neq(transform);
        visibility.set_if_neq(Visibility::Visible);
      } else {
        instance.entities[entity_index] =
          spawn_native_vector_tile_mesh(commands, instance, transform);
      }
    } else {
      let entity = spawn_native_vector_tile_mesh(commands, instance, transform);
      instance.entities.push(entity);
    }
  }

  hide_native_vector_tile_entities(&instance.entities[wrap_offsets.len()..], meshes);
}

struct LabelFrame<'a> {
  surface: BevyRenderSurface,
  cfg: &'a StyleConfig,
  font: &'a Handle<Font>,
  occupied: RTree<LabelRect<[f32; 2]>>,
}

fn update_native_vector_tile_label_instance(
  commands: &mut Commands,
  mut positions: Vec<PixelPosition>,
  frame: &mut LabelFrame<'_>,
  label: &mut NativeVectorTileLabelInstance,
  markers: &mut NativeVectorLabelMarkerQuery<'_, '_>,
  texts: &mut NativeVectorLabelTextQuery<'_, '_>,
) {
  let cfg = frame.cfg;
  let font_size = native_vector_label_font_size(label.base_font_size, cfg);
  let radius = cfg.markers.base_radius.min(cfg.markers.max_radius);
  let marker_size = Vec2::splat(radius * 2.0);
  let marker_color = native_vector_color(cfg.marker_dot.to_color());
  let text_offset_x = if label.show_marker {
    radius + cfg.markers.text_offset_x
  } else {
    0.0
  };
  {
    let width = label.layout.width(font_size, cfg);
    let (sin, cos) = label.rotation_radians.sin_cos();
    let bounds_width = width * cos.abs() + font_size * sin.abs();
    let bounds_height = width * sin.abs() + font_size * cos.abs();
    positions.retain(|&position| {
      reserve_label(
        &mut frame.occupied,
        position,
        bounds_width,
        bounds_height,
        label.centered,
        text_offset_x,
        radius,
      )
    });
  }
  for (entity_index, screen_pos) in positions.iter().copied().enumerate() {
    let bevy_pos = screen_to_bevy_2d(screen_pos, frame.surface);
    let marker_transform =
      Transform::from_xyz(bevy_pos.x, bevy_pos.y, NATIVE_VECTOR_LABEL_MARKER_Z);
    let text_transform = Transform::from_xyz(
      bevy_pos.x + text_offset_x,
      bevy_pos.y,
      NATIVE_VECTOR_LABEL_TEXT_Z,
    )
    .with_rotation(Quat::from_rotation_z(-label.rotation_radians));
    let existing = label.entities.get(entity_index).copied();
    let marker = update_native_vector_tile_label_marker(
      commands,
      existing.map(|copy| copy.marker),
      marker_transform,
      marker_color,
      marker_size,
      label.show_marker,
      markers,
    );
    let text = update_native_vector_tile_label_text(
      commands,
      existing.map(|copy| copy.text),
      text_transform,
      label,
      font_size,
      frame.font,
      texts,
    );

    if let Some(copy) = label.entities.get_mut(entity_index) {
      copy.marker = marker;
      copy.text = text;
    } else {
      label
        .entities
        .push(NativeVectorTileLabelCopy { marker, text });
    }
  }

  hide_native_vector_tile_label_entities(&label.entities[positions.len()..], markers, texts);
}

fn update_native_vector_tile_label_marker(
  commands: &mut Commands,
  entity: Option<Entity>,
  transform: Transform,
  color: Color,
  size: Vec2,
  visible: bool,
  markers: &mut NativeVectorLabelMarkerQuery<'_, '_>,
) -> Entity {
  if let Some(entity) = entity {
    if let Ok((_, mut marker_transform, mut sprite, mut visibility)) = markers.get_mut(entity) {
      marker_transform.set_if_neq(transform);
      if sprite.custom_size != Some(size) || sprite.color != color {
        sprite.custom_size = Some(size);
        sprite.color = color;
      }
      visibility.set_if_neq(if visible {
        Visibility::Visible
      } else {
        Visibility::Hidden
      });
      return entity;
    }
    commands.entity(entity).try_despawn();
  }

  commands
    .spawn((
      Sprite::from_color(color, size),
      transform,
      if visible {
        Visibility::Visible
      } else {
        Visibility::Hidden
      },
      BevyNativeVectorTileLabelMarker,
    ))
    .id()
}

fn update_native_vector_tile_label_text(
  commands: &mut Commands,
  entity: Option<Entity>,
  transform: Transform,
  label: &NativeVectorTileLabelInstance,
  font_size: f32,
  label_font: &Handle<Font>,
  texts: &mut NativeVectorLabelTextQuery<'_, '_>,
) -> Entity {
  let value = label.text.as_str();
  let color = label.text_color;
  let anchor = if label.centered {
    Anchor::CENTER
  } else {
    Anchor::CENTER_LEFT
  };

  if let Some(entity) = entity {
    if let Ok((
      _,
      mut text_transform,
      mut text,
      mut font,
      mut text_color,
      mut text_anchor,
      mut visibility,
    )) = texts.get_mut(entity)
    {
      text_transform.set_if_neq(transform);
      if text.0 != value {
        value.clone_into(&mut text.0);
      }
      let font_source = FontSource::Handle(label_font.clone());
      if font.font != font_source || font.font_size != FontSize::Px(font_size) {
        font.font = font_source;
        font.font_size = FontSize::Px(font_size);
      }
      text_color.set_if_neq(TextColor(color));
      text_anchor.set_if_neq(anchor);
      visibility.set_if_neq(Visibility::Visible);
      return entity;
    }
    commands.entity(entity).try_despawn();
  }

  commands
    .spawn((
      Text2d::new(value.to_string()),
      TextFont::from_font_size(font_size).with_font(label_font.clone()),
      TextColor(color),
      TextLayout::justify(Justify::Left),
      anchor,
      transform,
      BevyNativeVectorTileLabelText,
    ))
    .id()
}

fn spawn_native_vector_tile_mesh(
  commands: &mut Commands,
  instance: &NativeVectorTileMeshInstance,
  transform: Transform,
) -> Entity {
  commands
    .spawn((
      Mesh2d(instance.mesh.clone()),
      MeshMaterial2d(instance.material.clone()),
      transform,
      Visibility::Visible,
      BevyNativeVectorTileMesh,
    ))
    .id()
}

fn hide_native_vector_tile_entities(
  entities: &[Entity],
  meshes: &mut Query<(Entity, &mut Transform, &mut Visibility), With<BevyNativeVectorTileMesh>>,
) {
  for entity in entities {
    if let Ok((_, _, mut visibility)) = meshes.get_mut(*entity) {
      visibility.set_if_neq(Visibility::Hidden);
    }
  }
}

fn hide_native_vector_tile_label_entities(
  entities: &[NativeVectorTileLabelCopy],
  markers: &mut NativeVectorLabelMarkerQuery<'_, '_>,
  texts: &mut NativeVectorLabelTextQuery<'_, '_>,
) {
  for copy in entities {
    if let Ok((_, _, _, mut visibility)) = markers.get_mut(copy.marker) {
      visibility.set_if_neq(Visibility::Hidden);
    }
    if let Ok((_, _, _, _, _, _, mut visibility)) = texts.get_mut(copy.text) {
      visibility.set_if_neq(Visibility::Hidden);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn place_labels_keep_style_sizes_and_respect_the_cap() {
    let mut cfg = StyleConfig::default();
    for size in [10.0, 12.0, 14.0] {
      assert_eq!(native_vector_label_font_size(size, &cfg), size);
    }
    assert_eq!(native_vector_label_font_size(7.5, &cfg), 10.0);
    cfg.font_sizes.max_font_size = 13.0;
    assert_eq!(native_vector_label_font_size(14.0, &cfg), 13.0);
  }

  #[test]
  fn place_labels_reserve_space_for_centered_text_and_markers() {
    let mut occupied = RTree::new();
    let mut place = |x, y, centered| {
      reserve_label(
        &mut occupied,
        PixelPosition { x, y },
        60.0,
        12.0,
        centered,
        4.0,
        2.0,
      )
    };
    assert!(place(100.0, 100.0, true));
    assert!(!place(131.0, 100.0, false));
    assert!(place(145.0, 100.0, false));
    assert!(!place(220.0, 100.0, true));
    assert!(place(100.0, 122.0, true));
  }

  #[test]
  fn debug_polygon_ring_hit_detects_inside_point() {
    let ring = vec![
      PixelCoordinate::new(0.0, 0.0),
      PixelCoordinate::new(10.0, 0.0),
      PixelCoordinate::new(10.0, 10.0),
      PixelCoordinate::new(0.0, 10.0),
    ];

    assert!(point_in_ring(PixelCoordinate::new(5.0, 5.0), &ring));
    assert!(!point_in_ring(PixelCoordinate::new(15.0, 5.0), &ring));
  }

  #[test]
  fn debug_selection_uses_drawn_tile_and_falls_back_to_parent() {
    let config = crate::config::Config {
      tile_provider: Vec::new(),
      ..Default::default()
    };
    let mut layer =
      BevyTileLayer::new(config, crate::bevy_renderer::repaint::BevyWakeup::default());
    let click = PixelCoordinate::new(5.0, 0.5);
    let viewport = MapViewport {
      transform: crate::map::coordinates::Transform::default(),
      rect: crate::map::coordinates::PixelRect::default(),
    };
    let screen = PixelPosition {
      x: click.x + CANVAS_SIZE,
      y: click.y,
    };
    for zoom in 0..=2 {
      let tile = native_vector_request_tile_at(click, zoom);
      let mut feature = debug_test_feature(NativeVectorDebugGeometry::Points(vec![
        PixelCoordinate::new(click.x + f32::from(zoom), click.y),
      ]));
      feature.tile = tile;
      layer.loaded_native_vector_tiles.insert(
        tile,
        super::super::BevyNativeVectorTileEntry {
          instances: Vec::new(),
          labels: Vec::new(),
          debug_features: vec![feature],
        },
      );
    }
    let selected_zoom = |layer: &BevyTileLayer| {
      select_debug_feature(layer, viewport, screen).map(|hit| hit.feature.tile.zoom)
    };
    assert_eq!(selected_zoom(&layer), None);
    layer
      .plan
      .drawn
      .insert(native_vector_request_tile_at(click, 1));
    assert_eq!(selected_zoom(&layer), Some(1));
    layer
      .plan
      .drawn
      .insert(native_vector_request_tile_at(click, 0));
    assert_eq!(selected_zoom(&layer), Some(1));
    layer
      .plan
      .drawn
      .remove(&native_vector_request_tile_at(click, 1));
    assert_eq!(selected_zoom(&layer), Some(0));
  }

  #[test]
  fn debug_polygon_holes_are_not_hits() {
    let ring = |min, max| {
      vec![
        PixelCoordinate::new(min, min),
        PixelCoordinate::new(max, min),
        PixelCoordinate::new(max, max),
        PixelCoordinate::new(min, max),
      ]
    };
    let feature = debug_test_feature(NativeVectorDebugGeometry::Polygons(vec![
      ring(0.0, 1.0),
      ring(0.25, 0.75),
    ]));
    assert!(debug_feature_hit_score(&feature, PixelCoordinate::new(0.5, 0.5), 1.0, 1.0).is_none());
    assert!(debug_feature_hit_score(&feature, PixelCoordinate::new(0.1, 0.5), 1.0, 1.0).is_some());
  }

  #[test]
  fn debug_line_hit_respects_tolerance() {
    let feature = debug_test_feature(NativeVectorDebugGeometry::Lines(vec![vec![
      PixelCoordinate::new(0.0, 0.0),
      PixelCoordinate::new(10.0, 0.0),
    ]]));

    assert!(debug_feature_hit_score(&feature, PixelCoordinate::new(5.0, 0.5), 1.0, 1.0).is_some());
    assert!(debug_feature_hit_score(&feature, PixelCoordinate::new(5.0, 2.0), 1.0, 1.0).is_none());
  }

  fn debug_test_feature(geometry: NativeVectorDebugGeometry) -> NativeVectorDebugFeature {
    NativeVectorDebugFeature {
      tile: Tile {
        x: 0,
        y: 0,
        zoom: 0,
      },
      feature_index: 0,
      source_layer: "test".to_string(),
      geometry_type: "LineString".to_string(),
      feature_class: "test".to_string(),
      feature_kind: None,
      feature_kind_detail: None,
      feature_name: None,
      style_summary: "test".to_string(),
      bounds: NativeVectorTileBounds::from_min_max(
        PixelCoordinate::new(0.0, 0.0),
        PixelCoordinate::new(10.0, 1.0),
      ),
      geometry,
      properties: Vec::new(),
    }
  }
}
