use super::{BevyTileLayer, BevyTileRuntime, CoordinateDisplayMode, MAX_PRELOAD_TILES};
use crate::{
  bevy_renderer::map::BevyMapViewport,
  map::coordinates::{Tile, TilePriority, generate_preload_tiles},
};
use bevy::prelude::*;
use std::collections::{HashMap, HashSet};

/// A single snapshot of tile availability for sprites, meshes, labels and picking.
#[derive(Default)]
pub(super) struct TilePlan {
  pub visible: Vec<Tile>,
  preload: Vec<(Tile, TilePriority)>,
  pub owners: HashMap<Tile, Tile>,
  pub drawn: HashSet<Tile>,
  pub ordered: Vec<Tile>,
  pub retired: Vec<Tile>,
}

impl TilePlan {
  fn resolve(&mut self, loaded: impl Fn(&Tile) -> bool) {
    self.owners.clear();
    std::mem::swap(&mut self.ordered, &mut self.retired);
    self.ordered.clear();
    self.drawn.clear();
    for &requested in &self.visible {
      let mut candidate = Some(requested);
      while let Some(tile) = candidate {
        if loaded(&tile) {
          self.owners.insert(requested, tile);
          if self.drawn.insert(tile) {
            self.ordered.push(tile);
          }
          break;
        }
        candidate = tile.parent();
      }
    }

    self
      .ordered
      .sort_unstable_by_key(|t| std::cmp::Reverse(t.zoom));
    self.retired.retain(|tile| !self.drawn.contains(tile));
  }
}

#[expect(
  clippy::needless_pass_by_value,
  reason = "Bevy injects system parameters by value"
)]
pub(super) fn prepare_tiles(
  mut commands: Commands,
  mut layer: ResMut<BevyTileLayer>,
  viewport: Res<BevyMapViewport>,
  runtime: Res<BevyTileRuntime>,
) {
  for entity in layer.stale_entities.drain(..) {
    commands.entity(entity).try_despawn();
  }
  let mut plan = std::mem::take(&mut layer.plan);
  let visible = viewport
    .get()
    .filter(|_| layer.visible)
    .map(|viewport| layer.visible_tiles(viewport))
    .unwrap_or_default();
  if visible != plan.visible {
    plan.visible = visible;
    plan.preload.clear();
  }

  let native = layer.native_vector_tiles_active();
  let grid_only = layer.coordinate_display_mode == CoordinateDisplayMode::GridOnly;
  if !grid_only && !plan.visible.is_empty() {
    let preload = layer.preload_enabled
      && layer
        .tile_loader()
        .is_some_and(|loader| loader.allows_preloading());
    if preload && plan.preload.is_empty() {
      plan.preload = generate_preload_tiles(&plan.visible);
      plan.preload.truncate(MAX_PRELOAD_TILES);
    }
    let current = plan
      .visible
      .iter()
      .map(|&tile| (tile, TilePriority::Current));
    let extra = plan.preload.iter().copied().filter(|_| preload);
    for (tile, priority) in current.chain(extra) {
      if native {
        layer.request_native_vector_tile(tile, priority, &runtime.0);
      } else {
        layer.request_tile(tile, priority, &runtime.0);
      }
    }
  }

  plan.resolve(|tile| match (grid_only, native) {
    (true, _) => false,
    (false, true) => layer.loaded_native_vector_tiles.contains_key(tile),
    (false, false) => layer.loaded_tiles.contains_key(tile),
  });
  layer.plan = plan;
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn vector_mesh_is_reused_after_grid_mode_and_despawned_on_replacement_and_clear() {
    use crate::{
      bevy_renderer::{
        surface::BevyRenderSurface,
        tiles::{
          BevyTileResult, NativeVectorTileBounds, NativeVectorTileMeshSpec, native_vector, results,
        },
      },
      config::{Config, TileType},
      map::{
        coordinates::{PixelCoordinate, PixelPosition, PixelRect},
        tile_loader::TileSource,
        viewport::MapViewport,
      },
    };
    let mut config = Config {
      tile_cache_dir: None,
      ..Default::default()
    };
    config
      .tile_provider
      .retain(|provider| provider.tile_type == TileType::Vector);
    let mut layer =
      BevyTileLayer::new(config, crate::bevy_renderer::repaint::BevyWakeup::default());
    layer.tile_source = TileSource::Cache;
    layer.set_preload_enabled(false);
    let view = MapViewport {
      transform: crate::map::coordinates::Transform::default(),
      rect: PixelRect::from_min_max(PixelPosition::default(), PixelPosition { x: 64.0, y: 64.0 }),
    };
    let tile = layer.visible_tiles(view)[0];
    let mut viewport = BevyMapViewport::default();
    viewport.set(Some(view));
    let mut app = App::new();
    app
      .insert_resource(layer)
      .insert_resource(viewport)
      .insert_resource(BevyTileRuntime(tokio::runtime::Handle::current()))
      .init_resource::<BevyRenderSurface>()
      .init_resource::<Assets<Image>>()
      .init_resource::<Assets<Mesh>>()
      .init_resource::<Assets<ColorMaterial>>()
      .add_systems(
        Update,
        (
          results::collect_finished_tiles,
          prepare_tiles,
          native_vector::update_native_vector_tiles,
        )
          .chain(),
      );
    let load = |app: &mut App| {
      let layer = app.world().resource::<BevyTileLayer>();
      layer
        .sender
        .send(BevyTileResult::NativeVectorReady {
          generation: layer.generation,
          tile,
          meshes: vec![NativeVectorTileMeshSpec {
            mesh: Mesh::from(Rectangle::default()),
            color: Color::WHITE,
            bounds: NativeVectorTileBounds::from_min_max(
              PixelCoordinate::new(1.0, 1.0),
              PixelCoordinate::new(8.0, 8.0),
            ),
            origin: PixelCoordinate::new(1.0, 1.0),
            z: 0.0,
          }],
          labels: vec![],
          debug_features: vec![],
        })
        .unwrap();
      app.update();
      app
        .world()
        .resource::<BevyTileLayer>()
        .loaded_native_vector_tiles[&tile]
        .instances[0]
        .entities[0]
    };
    let entity = load(&mut app);
    for (mode, expected) in [
      (CoordinateDisplayMode::GridOnly, Visibility::Hidden),
      (CoordinateDisplayMode::Off, Visibility::Visible),
    ] {
      app
        .world_mut()
        .resource_mut::<BevyTileLayer>()
        .coordinate_display_mode = mode;
      app.update();
      assert_eq!(app.world().get::<Visibility>(entity), Some(&expected));
    }
    let replacement = load(&mut app);
    assert!(app.world().get_entity(entity).is_err());
    app
      .world_mut()
      .resource_mut::<BevyTileLayer>()
      .set_visible(false);
    app.update();
    assert!(app.world().get_entity(replacement).is_err());
  }

  #[test]
  fn interleaved_siblings_share_one_draw_and_switch_to_exact_tiles() {
    let a = Tile {
      x: 0,
      y: 0,
      zoom: 2,
    };
    let b = Tile { y: 1, ..a };
    let first = a.children();
    let second = b.children();
    let mut plan = TilePlan {
      visible: vec![first[0], second[0], first[1], second[1]],
      ..Default::default()
    };
    plan.resolve(|tile| tile.zoom == 2);
    assert_eq!(plan.ordered.len(), 2);
    assert_eq!(plan.owners[&first[1]], a);
    assert_eq!(plan.owners[&second[1]], b);
    assert_eq!(plan.retired, []);

    plan.resolve(|tile| tile.zoom == 2 || *tile == first[0]);
    assert_eq!(plan.ordered[0], first[0]);
    assert_eq!(plan.owners[&first[0]], first[0]);
    assert_eq!(plan.owners[&first[1]], a);
    assert_eq!(plan.retired, []);

    plan.resolve(|_| true);
    assert_eq!(plan.retired.len(), 2);
    assert!(plan.retired.contains(&a) && plan.retired.contains(&b));
    plan.visible.clear();
    plan.resolve(|_| true);
    assert_eq!(plan.retired.len(), 4);
    assert!(plan.ordered.is_empty() && plan.owners.is_empty());
    plan.resolve(|_| true);
    assert_eq!(plan.retired, []);
  }
}
